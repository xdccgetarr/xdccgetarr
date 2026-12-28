# Building from source

With Docker, from the root of the repository:

```bash
docker build -t xdccgetarr .
```

Then use `image: xdccgetarr` in the compose file.

Without Docker you need [Rust](https://rustup.rs) 1.90 or later, a C compiler and Node.js:

```bash
(cd ui && npm ci && npm run build)
cargo build --release --manifest-path rust/Cargo.toml
mkdir -p xg
cp rust/target/release/xg xg/
cp -r ui/dist xg/ui
xg/xg
```

The data goes to `~/.config/XG/`. XG doesn't run as root.

Tests: `cargo test` in `rust/`, `npm test` in `ui/`, and the [Lab](../tools/lab/README.md), which runs XG against a fake IRC network. [rust/README.md](../rust/README.md) says what is where.
