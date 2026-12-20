FROM fedora@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c

# /.wh.this_file_must_be_deleted
RUN touch /this_file_must_be_deleted
RUN rm /this_file_must_be_deleted

# /.wh.this_dir_must_be_deleted
RUN mkdir /this_dir_must_be_deleted && echo "content" > file
RUN rm -r /this_dir_must_be_deleted

# /this_dir_must_be_new/.wh..wh..opq
RUN mkdir /this_dir_must_be_new && echo "c1" > /this_dir_must_be_new/f1 && echo "c2" > /this_dir_must_be_new/f2
RUN rm -rf /this_dir_must_be_new && mkdir /this_dir_must_be_new && echo "c3" > /this_dir_must_be_new/f3
