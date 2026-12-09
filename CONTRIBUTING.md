# Contributing to Flinch

Thanks for helping. Flinch is intentionally small and fast, so please open an issue to discuss a
new feature before writing it. Bug reports and fixes are always welcome.

Development happens in the open on `main`, so open pull requests against `main`. Releases are tags
such as `v1.3.0`. Contributions are licensed under the same terms as the code they change.

AI-assisted contributions are welcome. Mention it in the pull request if a tool wrote a large part
of the change, make sure the change works and its tests pass, and be ready to answer questions
about it.

## Where to start

Flinch runs on Windows, macOS and Linux. Changes to one platform should leave the others as they
are; open an issue first for anything that crosses platforms so we can talk through the approach. On Windows, run `cargo xtask doctor` to check your setup; on Linux, install the
[Linux prerequisites](#linux-prerequisites) instead. Read the
[architecture overview](docs/architecture.md) first. Each row names where the code lives and the
nearest quiet check; broaden validation when a change crosses boundaries.

| Change | Code | Nearest quiet check |
| --- | --- | --- |
| Settings behavior or controls | `src/settings/`, `crates/settings/` | `cargo xtask test:settings` |
| Screenshot selection or annotations | `src/overlay/screenshot/`, `src/overlay/selection/` | `cargo test --no-default-features --features native-settings --lib overlay::screenshot -- --test-threads=1` |
| Recording lifecycle, timing or encoding | `src/video/controller/` | The nearest filtered test, then `cargo xtask test:recording` |
| Native video engine or lab | `crates/video-engine/`, `crates/video-lab/` | `cargo xtask test:video` |
| Tray, hotkeys, activation or native services | `src/app/`, `src/commands/` | `cargo xtask test:run` |
| Defaults, catalogs or packaging inputs | `resources/`, `messages/`, `crates/xtask/src/checks.rs` | `cargo xtask check:contracts` |
| Direct-download installer | `crates/installer/`, `windows/installer/` | `cargo xtask test:installer` |
| Docs | `README.md`, `CONTRIBUTING.md`, `docs/` | `cargo xtask check:docs` |
| Linux code (on a Linux machine) | `*_linux.rs` files, `crates/video-engine/src/linux/` | `cargo xtask test:linux`, then `cargo xtask check:linux` |
| Development tooling | `crates/xtask/`, `scripts/` | `cargo xtask test:tooling` |

`cargo xtask test:run --list` previews what a test mode runs before you start it.

### Linux prerequisites

The Linux build needs a C toolchain, `nasm`, `clang` and these development libraries.

Debian and Ubuntu:

```sh
sudo apt install build-essential pkg-config nasm clang libclang-dev libpipewire-0.3-dev \
  libfontconfig1-dev libfreetype-dev libasound2-dev libxkbcommon-dev libwayland-dev
```

Fedora:

```sh
sudo dnf install gcc pkgconf-pkg-config nasm clang clang-devel pipewire-devel fontconfig-devel \
  freetype-devel alsa-lib-devel libxkbcommon-devel wayland-devel
```

## A few rules

- **Quiet checks by default.** Commands ending in `:desktop` open windows, capture the screen or
  register hotkeys; run them only when you mean to.
- **Bug fixes come with a test** that fails before the fix. Coverage must not drop below
  `scripts/coverage-policy.json` (`cargo xtask test:coverage`).
- **No panics:** production code doesn't use `unwrap()`, `expect()` or `panic!()`. Handle errors
  and timeouts explicitly.
- **User-facing text** goes through the `messages/` catalogs, in every supported language.

## License

The app is licensed under [GPL-3.0-only](LICENSE) and the installer under the MIT License; see
[NOTICE.md](NOTICE.md). The Flinch name and logo are covered by the
[trademark policy](TRADEMARKS.md).
