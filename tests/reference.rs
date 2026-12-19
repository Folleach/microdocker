use microdocker::reference::SimpleReference;

#[test]
fn parse_full_with_tag() {
    assert_eq!(
        SimpleReference::parse("localhost:5000/fedora_wh:latest"),
        SimpleReference::new(Some("localhost:5000"), "fedora_wh", Some("latest"), None),
    );
}

#[test]
fn parse_path_only() {
    assert_eq!(
        SimpleReference::parse("fedora"),
        SimpleReference::new(None, "fedora", None, None),
    );
}

#[test]
fn parse_path_and_tag() {
    assert_eq!(
        SimpleReference::parse("fedora:43"),
        SimpleReference::new(None, "fedora", Some("43"), None),
    );
}

#[test]
fn parse_path_adds_library_for_docker_hub() {
    assert_eq!(SimpleReference::parse("fedora:43").path(), "library/fedora");
}

#[test]
fn parse_path_keeps_namespace() {
    assert_eq!(SimpleReference::parse("user/fedora").path(), "user/fedora");
}

#[test]
fn parse_path_keeps_custom_registry() {
    assert_eq!(SimpleReference::parse("localhost:5000/fedora_wh").path(), "fedora_wh");
}

