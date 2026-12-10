# Netsim Slirp Actor

This crate implements `SlirpActor`, which routes Layer-2 Ethernet frames between
guest network clients and either the pure-Rust `slirp` backend (`SlirpBackend::Native`)
or the C `libslirp` FFI backend (`SlirpBackend::CFfi`).

## Features

- `cuttlefish` (enabled by default): Selects `SlirpBackend::Native` by default
  and redirects `SlirpBackend::CFfi` requests to `SlirpBackend::Native`.
- `http-proxy` (enabled by default): Required when `cuttlefish` is disabled;
  enables HTTP proxy support via `http-proxy`.
- `libslirp-rs`: Required when `cuttlefish` is disabled; enables the C
  `libslirp` FFI backend.
- `testing`: Enables actor/model test helpers.

## Building and Testing

### Default (Cuttlefish / Native backend)

Used by standalone Bazel (`--config=standalone`), Soong, and default Cargo builds:

```bash
cd src
cargo test -p slirp-actor
```

### C `libslirp` FFI backend

In-tree Bazel CI exercises the C `libslirp` backend (without `cuttlefish`):

```bash
bazel test //src/slirp-actor:test //src/slirp-actor:integration-test
```

To run the same C `libslirp` path with Cargo (including the
`#[cfg(not(feature = "cuttlefish"))]` HTTP-proxy unit tests and real C-FFI
parity tests), disable default features, enable `libslirp-rs` and
`http-proxy`, and point `OBJS_PATH` at a directory containing
`archives/liblibslirp.a` and `lib64/libglib2_<platform>.*`:

```bash
cd src
OBJS_PATH=/path/to/objs cargo test -p slirp-actor \
  --no-default-features --features libslirp-rs,http-proxy
```
