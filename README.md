# FerrisCore

The minimal base of Ferris: **9 crates**, with no verticals and no WASM host.

- `ferris-core`, `ferris-macro`, `ferris-db`, `ferris-schema`,
  `ferris-document`, `ferris-api`, `ferris-auth`, `ferris-web-shared`,
  `ferris-web-ui`.

The full product (Desk, verticals, WASM, server and CLI) lives in
[`FerrisFramework`](https://github.com/OpenFerris/FerrisFramework), which depends
on this repository through `../../FerrisCore/ferris-*` paths. The two checkouts
must be **siblings**:

```text
ferris/
├── FerrisCore/
└── FerrisFramework/
```

## Build

The canonical environment is this repository's container (`Dockerfile` +
`compose.yaml`), with Rust 1.100.0 pinned:

```bash
docker compose run --rm ferris cargo check --workspace --all-targets
docker compose run --rm ferris cargo test --workspace -j 2 -- --test-threads=1
```

## Links

- Framework and product: <https://github.com/OpenFerris/FerrisFramework>
- Documentation: <https://openferris.github.io/FerrisDocs/>
- Development rules: [`AGENTS.md`](AGENTS.md)

## Branches

`develop` is the integration branch (the default) and `master` is production.
Working PRs target `develop`; `release/*` and `hotfix/*` are the only branches
merged into `master`.
