# Contributing to Tern

Thanks for your interest! Tern aims to be the fastest and nicest Markdown editor
on the Mac, and contributions of every size help.

## Getting started

```sh
cargo run -- some-file.md     # run the app (macOS)
cargo test --workspace        # run all tests
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

Read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) first. It's short.

## Guidelines

- **Put logic in `tern_core` and test it there.** Any editing behavior that
  doesn't depend on pixels belongs in `tern_core` with a unit test. The `tern`
  crate should stay a thin rendering and input layer.
- **Performance is a feature.** Avoid work proportional to document size on
  the per-keystroke or per-frame path. If you must add some, leave a note and
  open an issue for the incremental version.
- **Feel native.** Follow macOS conventions for keybindings, menus and dialogs.
- **Keep PRs focused.** One feature or fix per PR, with a short description of
  what changed and how you tested it. For UI changes, add a screenshot or a
  screen recording.
- CI must pass: build, tests, `clippy -D warnings` and `rustfmt`.

## Reporting bugs

Please include your macOS version, your Mac model (Apple Silicon or Intel),
steps to reproduce, and a sample Markdown file if relevant.

## License

By contributing, you agree that your contributions will be dual-licensed under
MIT and Apache 2.0, as described in the README.
