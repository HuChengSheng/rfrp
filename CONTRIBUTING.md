# Contributing to rfrp

[简体中文](CONTRIBUTING_zh.md) · [Code of conduct](CODE_OF_CONDUCT.md)

We welcome issues and pull requests in English or Chinese. Documentation fixes, small examples and reproducible bug reports are useful contributions.

## Report a problem or suggest a change

[Search existing issues](https://github.com/HuChengSheng/rfrp/issues) first. If you find a match, add any new details there. Otherwise, [report a bug, propose a feature or ask a question](https://github.com/HuChengSheng/rfrp/issues/new/choose).

Remove credentials, connection keys and private information from logs, screenshots and configurations. [Report suspected vulnerabilities privately](https://github.com/HuChengSheng/rfrp/security/advisories/new). See the [security policy](SECURITY.md).

## Open a pull request

1. Fork the repository if you need a writable copy. Start a branch from the latest `main`. All changes to `main` go through a PR, including maintainer changes.
2. Keep the change focused. Small fixes can go straight to a PR. For major features or protocol changes, discuss the use case in an issue first.
3. Run checks for the affected area. Update examples and both languages of the user guides when behavior changes.
4. Open a PR against `main`. Explain why the change helps and how you tested it. Select the level of AI assistance. AI contributions are welcome. You are responsible for reviewing the result and explaining the changes.

## Build and test

See [build prerequisites](docs/usage.md#build-from-source). The client and gateway live in `client/` and `server/`. Shared Rust code is in `libs/`, the embedded SDKs in `sdk/rust/` and the dashboard in `web/`.

```sh
cargo build --locked --workspace --bins
cargo test --locked -p rfrp-config
```

Replace `rfrp-config` with the package you changed. Add a regression test for a bug when practical. For dashboard changes, run `make web` with Docker, include the updated files in `server/src/dashboard/assets/` and attach a screenshot for visual changes.

## Design principles

Use idiomatic Rust and keep the design simple. Choose secure defaults, handle errors and release resources on every exit path. Keep common setups easy to use. For performance changes, share before-and-after measurements under the same workload and settings.
