use bytes::Bytes;
use flate2::{bufread::GzDecoder};
use log::{info, trace, warn};
use microdocker::{
    cgroup, cgroup_statistics, command_args::{Commands, MicordockerCli}, common::{WithErrExt, create_if_not_exists, get_microdocker_data_directory, init_log}, image_repository::ImageRepository, ipc_commands::{CONTAINER_TO_MAIN_SYNC_UID_GID, MAIN_TO_CONTAINER_CONTINUE_AFTER_UID_GID}, libc_wrappers::{
        FsconfigCommand, Pid, PollResult, chroot, current_winsize, dup2, execve, fd_name, fork, fsconfig, fsmount, fsopen, get_pidfd_info, get_username, getpid, getuid, grantpt, mkdirat, mount, move_mount, open_tree, openat, pidfd_open, pivot_root, poll, prctl, recv_fd, send_fd, set_winsize, setsid, socket_read, socket_write, socketpair, symlink, take_slave_from_fd, umount, unlockpt, unshare
    }, models::{Descriptor, Image, ImageConfig, Index, Manifest}, reference::SimpleReference, seccomp::restrict_syscalls, termios_raii::TermiosState
};
use reqwest::{header::HeaderValue, Client, Response};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;
use core::panic;
use std::{
    collections::HashMap, env, error::Error, ffi::CString, fs::{self, File, OpenOptions}, io::{self, BufReader, Read, Seek, SeekFrom, Write}, mem::{self, ManuallyDrop}, os::fd::{AsRawFd, FromRawFd, OwnedFd}, path::PathBuf, process::{Command, Output}, vec
};
use libc::{MOVE_MOUNT_F_EMPTY_PATH, O_WRONLY, S_IRUSR, S_IWUSR, S_IXUSR, chmod, getgid, pollfd};
use clap::Parser;

const DEFAULT_REGISTRY_ADDRESS: &str = "https://registry-1.docker.io";
const WWW_AUTHENTICATE_HEADER_NAME: &str = "WWW-Authenticate";
const INDEX_SCHEMA: &str = "application/vnd.oci.image.index.v1+json";
const MANIFEST_V2_SCHEMA: &str = "application/vnd.docker.distribution.manifest.v2+json";
const MANIFEST_LIST_V2_SCHEMA: &str = "application/vnd.docker.distribution.manifest.list.v2+json";

const CGROUP_MICRODOCKER_GROUP: &str = "microdocker";
const CGROUP_CONTAINER_GROUP: &str = "container";

/*
data_directory structure:
    ~/.local/share/microdocker/container/<pid>/ - container runtime
    ~/.local/share/microdocker/image/ - image database
    ~/.local/share/microdocker/overlay2/ - image layers
*/

fn main() -> Result<(), Box<dyn std::error::Error>> {

    let cli = MicordockerCli::parse();
    let args = match cli.command {
        Commands::Run(args) => args,
    };

    init_log(args.verbose);

    trace!("create default directories if not exists");
    let data_directory = get_microdocker_data_directory()?;
    trace!("data directory: {}", &data_directory.to_string_lossy());
    let image_directory = create_if_not_exists(data_directory.join("image"), 0o700)?;
    let overlay_directory = create_if_not_exists(data_directory.join("overlay2"), 0o700)?;
    let containers_direcotry2 = create_if_not_exists(data_directory.join("containers"), 0o700)?;

    let pid = getpid();
    let current_container_directory = create_if_not_exists(containers_direcotry2.join(pid.to_string()), 0o700)?;
    let work_dir = create_if_not_exists(current_container_directory.join("work"), 0o700)?;
    let diff_dir = create_if_not_exists(current_container_directory.join("diff"), 0o700)?;
    let merged_dir = create_if_not_exists(current_container_directory.join("merged"), 0o700)?;

    let current_cgroup = {
        match init_cgroup() {
            Ok(group) => Some(group),
            Err(reason) => {
                info!("disable cgroup feature because {reason}");
                None
            }
        }
    };

    let reference = SimpleReference::parse(&args.reference);

    let images = ImageRepository::new(image_directory);
    let mut image: Option<Image> = images.get(&reference).with_err("failed to get image from local storage")?;

    if let None = image {
        info!("reference {} not found in local storage", &reference.to_string());

        let rt = tokio::runtime::Runtime::new().with_err("failed to create async runtime")?;
        image = rt.block_on(async {
            let manifest = get_manifest(&reference).await?;
            let digest = &manifest.config.as_ref().unwrap().digest;
            let image_reference = reference.with_hash(digest.as_ref().expect("digest is not present"));
            let image_blob = registry_get(&image_reference, "blobs").await?.json::<Image>().await?;
            let packed = download_layers(&reference, &manifest.layers).await;
            if let Err(err) = packed {
                return Err(format!("failed to download layers: {}", err).into());
            }
            unpack_layers(packed.unwrap(), &overlay_directory).await;

            images.append(vec![&reference, &image_reference], &manifest, &image_blob)?;

            trace!("manifest: {:#?}", &manifest);
            trace!("image: {:#?}", image_blob);
            images.get(&reference)
        })?;
    }

    let image = image.ok_or("image not found")?;
    let config = image.config.ok_or("image.config is omitted")?;
    if image.root_fs.fstype != "layers" {
        return Err("unsupported root_fs type, check the https://github.com/opencontainers/image-spec/blob/main/schema/config-schema.json for actual types. only 'layers' supported now".into());
    }

    trace!("prepare container runtime");

    let dev_tty = open_tree(&libc::AT_FDCWD, "/dev/tty", libc::OPEN_TREE_CLONE).with_err("failed to steal /dev/tty from host")?;
    let dev_null = open_tree(&libc::AT_FDCWD, "/dev/null", libc::OPEN_TREE_CLONE).with_err("failed to steal /dev/null from host")?;
    let sys_fd = open_tree(&libc::AT_FDCWD, "/sys", libc::OPEN_TREE_CLONE).with_err("failed to steal /sys from host")?;

    let (socket_main, socket_container) = socketpair().with_err("socketpair for main <-> container")?;

    if let Some(group) = &current_cgroup {
        prepare_cgroup(group).with_err("failed to preapre control cgrop")?;
    }

    let controller = ControllerProcessContext {
        main_pid: pid,
        has_terminal: true,
        mounts: DetachedMounts {
            dev_tty,
            dev_null,
            sys: sys_fd
        },
        cgroup: current_cgroup
    };

    match fork().with_err("failed to fork process for intermediate setup")? {
        0 => { /* just continue the current function */ },
        child_pid => {
            mem::drop(socket_container);
            microdocker_main_process(
                current_container_directory,
                child_pid,
                socket_main,
                controller
            )?;
            return Ok(());
        }
    }
    // intermediate process
    mem::drop(socket_main);
    let socket = socket_container;

    // impossible after unshare(CLONE_NEWCGROUP)
    if let Some(group) = &controller.cgroup {
        let container_group = openat(group, &CGROUP_CONTAINER_GROUP, libc::O_RDONLY)?;
        cgroup::move_self_into(&container_group).with_err("enter container cgroup")?;
    }

    trace!("unshare the process");
    unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS | libc::CLONE_NEWPID | libc::CLONE_NEWCGROUP)?;
    socket_write(&socket, CONTAINER_TO_MAIN_SYNC_UID_GID)?; // request main-process to continue
    match socket_read(&socket)? { // wait the main-process to set up uid/gid map to us
        Some(c) if c != MAIN_TO_CONTAINER_CONTINUE_AFTER_UID_GID => {
            return Err(format!("bad command, expected MAIN_TO_CONTAINER_CONTINUE_AFTER_UID_GID but received: {}", c).into())
        },
        None => {
            return Err("EOF from main".into());
        },
        _ => { }
    }

    {
        // This block mounting the rootfs, using mount API because mount syscall has a data length limitation,
        // which doesn't work for a large number of layers.
        // https://docs.kernel.org/filesystems/mount_api.html
        //
        // as a workaround we can use symlinks
        // https://github.com/moby/moby/commit/23e5c94cfb26eb72c097892712d3dbaa93ee9bc0

        trace!("setting up the rootfs");
        let lowers: Result<Vec<String>, Box<dyn Error>> = image.root_fs.diff_ids
            .iter()
            .map(|x| {
                let digest = SpecDigest::parse(x)?;
                return Ok(env::current_dir()?.join(&overlay_directory).join(digest.hash).into_os_string().into_string().unwrap());
            })
            .collect();

        let fs_fd = fsopen("overlay", 0)?;
        for lower in lowers?.into_iter().rev() {
            fsconfig(&fs_fd, FsconfigCommand::SetString, Some("lowerdir+"), Some(&lower), 0).with_err("failed to set lower dir")?;
        }
        fsconfig(&fs_fd, FsconfigCommand::SetString, Some("upperdir"), Some(&diff_dir.into_os_string().into_string().unwrap()), 0).with_err("failed to set upper dir")?;
        fsconfig(&fs_fd, FsconfigCommand::SetString, Some("workdir"), Some(&work_dir.into_os_string().into_string().unwrap()), 0).with_err("failed to set work dir")?;
        fsconfig(&fs_fd, FsconfigCommand::CmdCreate, Option::None, Option::None, 0).with_err("failed to create config command")?;
        let mnt_fd = fsmount(&fs_fd, 0, 0).with_err("failed to mount rootfs")?;

        let target: std::borrow::Cow<'_, str> = merged_dir.to_string_lossy();
        move_mount(Some(&mnt_fd), None, None, Some(&target), MOVE_MOUNT_F_EMPTY_PATH).with_err("failed to move rootfs to path")?;
    }

    match fork().with_err("failed to fork process to enter contianer with pid = 1")? {
        0 => { /* just continue */},
        container_pid => {
            let fd = pidfd_open(&container_pid).with_err("failed to take pidfd for container pid")?;
            send_fd(&socket, &fd)?;
            info!("intermediate ready to exit");
            return Ok(());
        }
    }
    // container process

    setsid().with_err("failed to create new session")?;

    // https://man7.org/linux/man-pages/man2/pivot_root.2.html#EXAMPLES
    let old_root = merged_dir.join("old_root");
    env::set_current_dir(&merged_dir)?;
    fs::create_dir(&old_root)?;
    pivot_root(&merged_dir, &old_root)?;
    env::set_current_dir("/")?;
    chroot(".")?;

    trace!("creating standard paths");

    create_mount("/proc", "proc", 0o555, libc::MS_NOEXEC | libc::MS_NODEV | libc::MS_NOSUID, None)?;
    create_mount("/dev", "tmpfs", 0o755, libc::MS_NOSUID | libc::MS_NOEXEC, Some("mode=755,size=65536k"))?;

    // https://docs.kernel.org/filesystems/devpts.html
    // https://man7.org/linux/man-pages/man8/mount.8.html (see "Mount options for devpts")
    create_mount("/dev/pts", "devpts", 0o755, libc::MS_NOSUID | libc::MS_NOEXEC, Some("newinstance,ptmxmode=0666,mode=0620"))?;
    symlink("pts/ptmx", "/dev/ptmx").with_err("failed to create /dev/ptmx symlink")?;

    if controller.has_terminal {
        let master = OpenOptions::new().read(true).write(true).open("/dev/ptmx").with_err("failed to create master terminal")?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let slave = take_slave_from_fd(&master)?;

        send_fd(&socket, &master).with_err("failed to send master fd to controller")?;

        dup2(&slave, &0)?;
        dup2(&slave, &1)?;
        dup2(&slave, &2)?;

        // mknod("/dev/tty", 0o666 | libc::S_IFCHR, libc::makedev(5, 0)).with_err("failed to create /dev/tty")?;
        File::create("/dev/tty").with_err("failed to create /dev/tty")?;
        move_mount(Some(&controller.mounts.dev_tty), None, None, Some("/dev/tty"), MOVE_MOUNT_F_EMPTY_PATH).with_err("failed to move /dev/tty")?;
        mem::drop(controller.mounts.dev_tty);

        // master and slave was closed here
    }

    // The mode argument specifies both the file mode to use and the type
    // of node to be created.  It should be a combination (using bitwise OR)
    // https://man7.org/linux/man-pages/man3/makedev.3.html
    // devices list: https://www.kernel.org/doc/Documentation/admin-guide/devices.txt
    // but there is a BIG problem: mknod doesn't work well in a user namespace.
    // we need to steal the devices from the init-namespace.
    // https://lore.kernel.org/all/20180705155120.22102-1-christian@brauner.io/
    // mknod("/dev/null", 0o666 | libc::S_IFCHR, libc::makedev(1, 3)).with_err("failed to create /dev/null")?;

    // https://man7.org/linux/man-pages/man2/open_tree.2.html#EXAMPLES
    File::create("/dev/null").with_err("failed to create /dev/null")?;
    move_mount(Some(&controller.mounts.dev_null), None, None, Some("/dev/null"), MOVE_MOUNT_F_EMPTY_PATH).with_err("failed to move /dev/null")?;
    mem::drop(controller.mounts.dev_null);

    move_mount(Some(&controller.mounts.sys), None, None, Some("/sys"), MOVE_MOUNT_F_EMPTY_PATH).with_err("failed to move /sys")?;
    mem::drop(controller.mounts.sys);
    create_mount("/sys/fs/cgroup", "cgroup2", 0o555, libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV | libc::MS_RDONLY, None)?;

    let working_dir = config.working_dir.as_ref().map(|s| if s.is_empty() { "/" } else { s }).unwrap_or(&"/");
    env::set_current_dir(working_dir).with_err("failed to set current dir to working directory")?;

    std::mem::drop(socket);

    let path = "/old_root";
    let mounts_file = "/proc/mounts";

    umount("/old_root", libc::MNT_DETACH).with_err("failed to unmount /old_root")?;
    // ensure that old_root is unmounted.
    // https://man7.org/linux/man-pages/man5/fstab.5.html
    let has_old_root = fs::read_to_string(mounts_file)
        .with_err("failed to read mount points")?
        .lines()
        .into_iter()
        .filter_map(|x| x.split_ascii_whitespace().nth(1))
        .any(|x| x.starts_with(path));
    if has_old_root {
        return Err("failed to umount detach the /old_root. starting the container will grant access to the host's file system.".into());
    }

    if args.restrict_syscalls {
        restrict_syscalls().with_err("failed to restrict syscalls")?;
    }

    let (cmd, process_args) = compile_cmd(&config)?;
    let envs: Vec<String> = config.env.unwrap_or_else(|| Vec::new());
    let envs = [args.envs, envs].concat();

    trace!("ready to exec!");
    trace!("exec: cmd: {}", cmd);
    trace!("exec: args: {:?}", process_args);
    trace!("exec: envs: {:?}", envs);
    execve(cmd, process_args, envs).with_err("faild to execute container")?;

    // imposible path because execve never return ok (it replcae the process)
    return Ok(());
}

fn microdocker_main_process(container_dir: PathBuf, intermediate_pid: i32, contaner_ipc: OwnedFd, context: ControllerProcessContext) -> Result<(), String> {
    info!("container stored in: {}", &container_dir.to_string_lossy());

    trace!("setting up main process as child subreaper");
    prctl(libc::PR_SET_CHILD_SUBREAPER).with_err("failed to set main process as child subreaper")?;

    unsafe {
        let host_uid = getuid();
        let host_gid = getgid();

        trace!("wait for the intermediate process to unshare");
        match socket_read(&contaner_ipc).with_err(&format!("failed to read CONTAINER_TO_MAIN_SYNC_UID_GID command"))? {
            Some(c) if c != CONTAINER_TO_MAIN_SYNC_UID_GID => {
                return Err(format!("bad command, expected CONTAINER_TO_MAIN_SYNC_UID_GID but received: {}", c))
            },
            None => {
                return Err(format!("EOF from container"));
            },
            _ => { }
        };
        trace!("setting up uid/gid mapping");

        // abount uid/gid mappings: https://blog.quarkslab.com/digging-into-linux-namespaces-part-2.html
        // abount subordinate uid/gid: https://man7.org/linux/man-pages/man5/subuid.5.html
        let uid_map = find_sub_mapping("/etc/subuid");
        if let Err(e) = &uid_map {
            info!("skip: subordinate user id not found: {}", e);
        }
        let gid_map = find_sub_mapping("/etc/subgid");
        if let Err(e) = &gid_map {
            info!("skip: subordinate group id not found: {}", e);
        }
        if let Err(e) = apply_mapping("newuidmap", uid_map.ok(), intermediate_pid, host_uid) {
            info!("error while applying uid mapping: {}", e);
        }
        if let Err(e) = apply_mapping("newgidmap", gid_map.ok(), intermediate_pid, host_gid) {
            info!("error while applying gid mapping: {}", e);
        }
        trace!("continue the intermediate process");
        socket_write(&contaner_ipc, MAIN_TO_CONTAINER_CONTINUE_AFTER_UID_GID)?;

        let container_pid = recv_fd(&contaner_ipc)?;
        let info = get_pidfd_info(&container_pid).with_err("failed to get pid")?;
        info!("container process id: {}", info.pid);

        // let mut waitpid_task = tokio::task::spawn_blocking(move || {
        //     loop {
        //         let pid = waitpid(-1, 0); 
        //         match pid {
        //             Ok(result) if result.0 == container_pid => {
        //                 info!("container process exited");
        //                 break;
        //             },
        //             Ok(result) => {
        //                 trace!("pid {} exited", result.0)
        //             },
        //             Err(v) => {
        //                 info!("waitpid error: {}", v);
        //                 break;
        //             }
        //         }
        //     }
        // });

        if context.has_terminal {
            info!("wait for terminal");

            let master = recv_fd(&contaner_ipc).with_err("failed to receive master fd")?;
            info!("container terminal master received: {}", master.as_raw_fd());

            let ws = current_winsize();
            set_winsize(&master, &ws).with_err("failed to set window size")?;
            info!("terminal size: {}x{}", ws.ws_col, ws.ws_row);

            // switch the current terminal to raw mode to proxy all bytes as is
            // see "Raw mode"
            // https://man7.org/linux/man-pages/man3/termios.3.html
            let termios = TermiosState::make_raw().with_err("failed to switch host terminal to raw mode")?;

            // todo: need to reap zombies until container is alive
            proxy(master, container_pid).with_err("main process supervisor error")?;

            // restore terminal
            mem::drop(termios);

            info!("supervisor done its job, remove the container state");
        } else {
            // let _ = waitpid_task.await;
        }

        // todo: make container removal stable.
        if let Err(e) = env::set_current_dir(&container_dir) {
            return Err(format!("failed to change directory to: {:#?}, error: {}", &container_dir, e).into());
        }
        let work_dir = container_dir.join("work").join("work").into_os_string().into_string().unwrap();
        let c_work_dir = CString::new(work_dir).unwrap();
        if chmod(c_work_dir.as_ptr(), S_IRUSR | S_IWUSR | S_IXUSR) == -1 {
            info!("Warning: failed to chmod work/work: {}", std::io::Error::last_os_error());
        };
        if let Err(e) = fs::remove_dir_all(container_dir) {
            info!("Warning: failed to remove container directory: {}", e);
        }
        info!("container {} stopped", context.main_pid);
        if let Some(group) = &context.cgroup {
            print_statistics(group);
        }
        return Ok(());
    }
}

fn ready(p: &pollfd) -> bool {
    p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
}

fn proxy(master: OwnedFd, pid: OwnedFd) -> Result<(), String> {
    let mut master = File::from(master);
    let mut stdin = ManuallyDrop::new(unsafe { File::from_raw_fd(io::stdin().as_raw_fd()) });
    let mut stdout = ManuallyDrop::new(unsafe { File::from_raw_fd(io::stdout().as_raw_fd()) });
    let mut buffer = [0u8; 8192];

    let mut master_open = true;
    let mut stdin_open = true;
    let mut container_alive = true;
    loop {
        if !master_open && !container_alive {
            break;
        }
        let mut fds = [
            pollfd { fd: if master_open { master.as_raw_fd() } else { -1 }, events: libc::POLLIN, revents: 0 },
            pollfd { fd: if stdin_open { stdin.as_raw_fd() } else { -1 }, events: libc::POLLIN, revents: 0 },
            pollfd { fd: pid.as_raw_fd(), events: libc::POLLIN, revents: 0}
        ];
        let result = poll(&mut fds)?;
        match result {
            PollResult::TimeOut => continue,
            PollResult::Count(_) => {},
        }
        if ready(&fds[0]) {
            match master.read(&mut buffer) {
                Ok(0) => {
                    master_open = false;
                    trace!("container master was closed");
                },
                Ok(n) => {
                    stdout.write_all(&buffer[..n]).with_err("failed to write master -> stdout")?;
                    stdout.flush().with_err("failed to flush master -> stdout")?;
                },
                // EIO when slave closed
                // https://github.com/torvalds/linux/blob/v7.0/drivers/tty/n_tty.c#L2140-L2141
                Err(_) => {
                    master_open = false;
                    trace!("container master was closed");
                },
            }
        }
        if ready(&fds[1]) {
            match stdin.read(&mut buffer) {
                Ok(0) => {
                    stdin_open = false;
                    trace!("host stdin was closed");
                },
                Ok(n) => {
                    master.write_all(&buffer[..n]).with_err("failed to write stdin -> master")?;
                    master.flush().with_err("failed to flush stdin -> master")?;
                },
                Err(e) => {
                    e.downcast().with_err("error while reading the host stdin")?;
                },
            }
        }
        if ready(&fds[2]) {
            info!("container process exited");
            container_alive = false;
        }
    }

    Ok(())
}

fn parse_www_authenticate(header: &HeaderValue) -> HashMap<String, String> {
    let value: &str = header.to_str().unwrap();
    if !value.starts_with("Bearer") {
        panic!("failed to authenticate: only Bearer tokens are support");
    };

    value.split_once(' ')
        .expect("")
        .1
        .split(',')
        .map(|part| part.trim())
        .filter_map(|part| {
            let parts = part.split_once('=');
            if let Some(parts) = parts { Some((parts.0.to_string(), parts.1.trim_matches('"').to_string())) } else { None }
        })
        .collect()
}

async fn get(url: &str) -> Result<Response, Box<dyn std::error::Error>> {
    let client = Client::new();
    let mut response = client
        .get(url)
        // https://distribution.github.io/distribution/spec/manifest-v2-2/#backward-compatibility
        .header("Accept", MANIFEST_V2_SCHEMA)
        .header("Accept", MANIFEST_LIST_V2_SCHEMA)
        .send().await?;

    if response.status() == 401 {
    let headers = std::mem::take(response.headers_mut());
        let header = headers.get(WWW_AUTHENTICATE_HEADER_NAME).expect(&format!("{:#?} header is not present", WWW_AUTHENTICATE_HEADER_NAME));
        let values = parse_www_authenticate(header);
        let response = client
            .get(&values["realm"])
            .query(&[
                ("service", &values["service"]),
                ("scope", &values["scope"])
            ])
            .send()
            .await?
            .json::<TokenResponse>()
            .await?;

        return Ok(client
            .get(url)
            .header("Accept", MANIFEST_V2_SCHEMA)
            .header("Accept", MANIFEST_LIST_V2_SCHEMA)
            .bearer_auth(response.token)
            .send()
            .await?);
    }

    Ok(response)
}

async fn registry_get(reference: &SimpleReference, content: &str) -> Result<Response, Box<dyn std::error::Error>> {
    let base = PathBuf::from(DEFAULT_REGISTRY_ADDRESS);
    let url: String = base
        .join("v2")
        .join(&reference.path)
        .join(content)
        .join(reference.tag())
        .to_str()
        .unwrap()
        .to_string();

    get(&url).await
}

// https://distribution.github.io/distribution/spec/api/#pulling-an-image-manifest
async fn get_manifest(reference: &SimpleReference) -> Result<Manifest, Box<dyn Error>> {
    let response = registry_get(reference, "manifests").await?;
    let content_type = response.headers().get("Content-Type").unwrap().to_str()?;

    if content_type == INDEX_SCHEMA {
        let index = response.json::<Index>().await?;
        let digest = index.manifests.first().expect("there is no manifests").digest.as_ref().unwrap();
        return Box::pin(get_manifest(&reference.with_hash(&digest))).await;
    }

    let result = Box::pin(response.json::<Manifest>()).await?;
    return Ok(result);
}

// https://distribution.github.io/distribution/spec/api/#pulling-a-layer
async fn get_blob(reference: &SimpleReference) -> Result<Bytes, Box<dyn Error>> {
    Ok(registry_get(reference, "blobs").await?.bytes().await?)
}

async fn download_layers(reference: &SimpleReference, layers: &Vec<Descriptor>) -> Result<PackedLayers, Box<dyn Error>> {
    let packed = PackedLayers::new()?;
    for layer in layers {
        let digest = match &layer.digest {
            Some(value) => value,
            None => return Err("digest is omited".into())
        };
        info!("pulling the layer: {}, size: {:#?}", digest, layer.size.unwrap_or_default());

        let body = get_blob(&reference.with_hash(&digest)).await.expect("failed to fetch blob");
        let tar_path = packed.location.join(&digest);
        let mut tar = File::create(&tar_path).expect("failed to create tar file");
        let mut gzip = GzDecoder::new(BufReader::new(body.as_ref()));
        io::copy(&mut gzip, &mut tar).expect("failed to extract layer");
    }

    Ok(packed)
}

async fn unpack_layers(source: PackedLayers, destination: &PathBuf) {
    for source in fs::read_dir(&source.location).expect("failed to read temp dir") {
        if let Ok(entry) = source {
            let mut tar = File::open(&entry.path()).unwrap();
            let mut hasher = Sha256::new();
            io::copy(&mut tar, &mut hasher).unwrap();
            let hash = format!("{:x}", hasher.finalize());
            let destination = destination.join(hash);

            tar.seek(SeekFrom::Start(0)).unwrap();
            let mut archive = Archive::new(tar);
            archive.unpack(destination).unwrap();
        }
    }
}

// https://docs.docker.com/reference/dockerfile/#understand-how-cmd-and-entrypoint-interact
// https://github.com/moby/moby/blob/v28.5.2/daemon/container.go#L172
fn compile_cmd(config: &ImageConfig) -> Result<(String, Vec<String>), Box<dyn Error>> {
    let entrypoint = config.entrypoint.as_deref().unwrap_or_default();
    let cmd = config.cmd.as_deref().unwrap_or_default();
    let args = [entrypoint, cmd].concat();

    let command = args.first().ok_or("entrypoint and cmd are empty")?.clone();
    Ok((command, args))
}

fn find_sub_mapping(filename: &str) -> Result<(u32, u32), String> {
    let uid = getuid();
    let uid_formatted = format!("{}", uid);
    let name = get_username(uid).with_err("failed to get username")?;
    trace!("finding subordinate in: {filename}, for uid: {uid} or name: {:?}", name);

    let file = fs::read_to_string(filename).with_err(&format!("failed to read: {}", &filename))?;
    for line in file.lines() {
        let array = line.split(':').collect::<Vec<&str>>();
        if array.len() != 3 {
            continue;
        }
        let user = array[0];
        if user != uid_formatted && name.as_ref().map_or(false, |n| n != user){
            continue;
        }
        let lower = array[1].parse::<u32>().unwrap();
        let count = array[2].parse::<u32>().unwrap();

        trace!("found subordinate: ({}, {})", lower, count);
        return Ok((lower, count));
    }

    return Err("mapping not found".to_owned());
}

fn apply_mapping(program: &str, sub: Option<(u32, u32)>, intermediate_pid: i32, host_id: u32) -> Result<Output, String> {
    let mut command = Command::new(program);
    command
        .arg(intermediate_pid.to_string())
        .arg("0").arg(host_id.to_string()).arg("1");
    return (match sub {
        Some(sub) => command.arg("1").arg(sub.0.to_string()).arg(sub.1.to_string()).output(),
        None => command.output(),
    }).with_err(&format!("failed to call '{}'", program));
}

fn create_mount(target: &str, fs: &str, mode: u32, flags: u64, data: Option<&str>) -> Result<(), String> {
    let target_dir = create_if_not_exists(target.into(), mode).with_err(&format!("failed to create mount point: {}", target))?;
    mount(&fs, &target_dir, &fs, flags, data).with_err(&format!("failed to mount {} as {}", target, fs))?;

    Ok(())
}

fn init_cgroup() -> Result<OwnedFd, String> {
    let group = cgroup::get_current()?;

    let procs = cgroup::get_procs_in_group(&group).with_err("failed to ensure group ownership")?;
    if procs.len() > 1 || (procs.len() == 1 && !procs.first().unwrap().eq(&getpid())) {
        return Err("current control group contains more than one process. microdocker will not interfere with someone else's group. use 'systemd-run --user --scope -p Delegate=yes microdocker run ...' or something like instead".into());
    }

    return Ok(group);
}

fn prepare_cgroup(group: &OwnedFd) -> Result<(), String> {
    info!("preparing control group: {}", fd_name(group));

    mkdirat(&group, &CGROUP_MICRODOCKER_GROUP, 0o755)?;
    mkdirat(&group, &CGROUP_CONTAINER_GROUP, 0o755)?;
    let microdocker_group = openat(&group, &CGROUP_MICRODOCKER_GROUP, libc::O_RDONLY)?;

    cgroup::move_self_into(&microdocker_group)?;

    let mut subtree_control_file = File::from(openat(&group, "cgroup.subtree_control", O_WRONLY)?);
    subtree_control_file.write_all(b"+cpu +memory").with_err("failed to enable cgroup controllers for the child groups")?;

    return Ok(());
}

fn print_statistics(group: &OwnedFd) {
    for name in [CGROUP_MICRODOCKER_GROUP, CGROUP_CONTAINER_GROUP] {
        if let Err(e) = cgroup_statistics::print(group, name) {
            warn!("failed to read statistics of cgroup '{name}': {e}");
        }
    }
}

struct PackedLayers {
    location: PathBuf
}

impl PackedLayers {
    pub fn new() -> Result<PackedLayers, Box<dyn Error>> {
        // todo: you can generate random path instead of 'microdocker-pull' to parallel pulling images
        let temp_dir = env::temp_dir().join("microdocker-pull");
        if fs::read_dir(&temp_dir).is_ok() {
            return Err(format!("path {:#?} already exists, maybe another instance of microdocker is pulling images?", &temp_dir).into());
        }
        fs::create_dir_all(&temp_dir)?;

        Ok(PackedLayers { location: temp_dir })
    }
}

impl Drop for PackedLayers {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.location) {
            info!("failed to remove location: {}, error: {}", self.location.display(), err);
        }
    }
}

struct SpecDigest {
    alg: String,
    hash: String
}

impl SpecDigest {
    pub fn parse(value: &str) -> Result<SpecDigest, Box<dyn Error>> {
        if let Some((alg, hash)) = value.split_once(':') {
            return Ok(SpecDigest { alg: alg.to_owned(), hash: hash.to_owned() });
        }

        return Err(format!("unable to parse digest: {}", value).into());
    }
}

#[derive(Deserialize, Debug)]
struct TokenResponse {
    token: String
}

struct ControllerProcessContext {
    main_pid: Pid,
    has_terminal: bool,
    mounts: DetachedMounts,
    cgroup: Option<OwnedFd>
}

struct DetachedMounts {
    dev_tty: OwnedFd,
    dev_null: OwnedFd,
    sys: OwnedFd
}
