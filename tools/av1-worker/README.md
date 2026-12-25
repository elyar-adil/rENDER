# Optional AV1 decoder worker

Experimental Linux-only worker for typed bounded AV1 video decoding. It does
not read media paths or access a network. Its host must start it with a hard
address-space limit of at most 320 MiB and verify its protocol handshake.
The worker independently checks its actual kernel limit and parent process.

Build explicitly with the system libdav1d development files and the locked
safe Rust wrapper: `cargo build --manifest-path tools/av1-worker/Cargo.toml --release --locked`.
It is not a default workspace dependency, desktop artifact, or media capability
advertisement. Non-Linux hosts fail closed until a separately verified safe
process memory bound and platform integration are available.
