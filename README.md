# fyde-sdk

Rust client library for a fyde server. It handles accounts (OPAQUE password authentication), end-to-end encrypted documents synced through the server's changelog, and Lua scripts, listed and fetched from the script store (fyde-lab/store): parsers that classify documents and scrapers that fetch them from third-party sites. It is a plain Rust library: the Kotlin Multiplatform app (`../application`) reaches it through its own native bindings crate (`application/sdkBridge/rust`).

```rust
use fyde_sdk::{Client, ClientConfig, LogLevel, Storage};

let client = Client::init(ClientConfig {
    url: "http://127.0.0.1:40051".into(),
    // The script store, where scripts and their icons come from.
    store_url: "http://127.0.0.1:40060".into(),
    client_name: "desktop".into(),
    // The database lands at fyde-data/desktop/fyde.db.
    storage: Storage::Disk("fyde-data".into()),
    log_level: LogLevel::Info,
    on_log: None,
    on_document_change: None,
    on_scraper_progress: None,
    on_scraper_question: None,
})
.await?;

client.users().login("alice", "correct horse", "laptop").await?;
let documents = client.documents().list(0, 20).await?;
```

## Building

Requirements:

- Rust 1.98 or later.
- `protoc`.
- On Linux, the D-Bus development package used by the Secret Service keyring, and the WebKitGTK/GTK ones `browser-wry/` (the desktop webview the scrapers' embedded browser runs on) needs.

`../shell.nix` provisions all of these.

The gRPC protos come from the Buf Schema Registry module `buf.build/fyde-lab/api`, so a build needs either:

- `buf` on `PATH` with network access to `buf.build`, or
- a local checkout of the protos (`protos/` in [`server`](https://github.com/fyde-lab/server)), pointed to by `FYDE_PROTO_DIR`.

```sh
cargo build                                  # protos from the BSR
FYDE_PROTO_DIR=../server/protos cargo build  # protos from a local checkout
```

## Testing

```sh
cargo test --workspace       # unit tests
cargo clippy --workspace --all-targets
cargo fmt --all --check
```

The end-to-end suites, which drive a real `Client` against a real server, live in the [`server`](https://github.com/fyde-lab/server) repository's `tests/`.

## Further reading

`CLAUDE.md` describes the architecture domain by domain, along with the conventions for layering, testing and errors.

## License

`fyde-sdk` is free software: you can redistribute it and/or modify it under the terms of the
[GNU Affero General Public License](LICENSE) as published by the Free Software Foundation, either
version 3 of the License, or (at your option) any later version.
