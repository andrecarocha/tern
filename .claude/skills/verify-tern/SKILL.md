---
name: verify-tern
description: Drive the real Tern macOS Markdown editor (GPUI desktop app) to prove a change works. Launches the release build on a scratch copy of a Markdown file, sends real clicks and keystrokes, screenshots the window, and checks the saved file. Use after any change to crates/tern (editor rendering, Source/Formatted live preview, tables, outline, titlebar, saving) before calling it done.
---

# Verify Tern

Tern is a native macOS app with no web view or test harness for its UI. `tern_core` unit tests (`cargo test -p tern_core`) prove the text logic. They do not prove what's on screen. This skill drives the real window with synthetic macOS input and window screenshots.

Everything goes through one script, `.claude/skills/verify-tern/scripts/tern-drive`, run from the repo root. Call it `D` below:

```sh
D=.claude/skills/verify-tern/scripts/tern-drive
```

## Prerequisites

- Rust via rustup (`~/.cargo/env`). The repo's `.cargo/config.toml` pins `/usr/bin/cc`, so a `cc` wrapper earlier on PATH can't break linking. Full Xcode is not needed, because gpui's `runtime_shaders` feature compiles Metal shaders at launch.
- `swiftc` (Command Line Tools) builds four tiny helpers: `winid` finds the window, `click` posts a single click, `dclick` posts a numbered click run, and `scroll` posts pixel scroll events.
- The terminal running the agent needs **Screen Recording** (for `screencapture -l`) and **Accessibility** (for `osascript` keystrokes and CGEvent clicks) under System Settings › Privacy & Security. Without them, screenshots come back blank or clicks do nothing. Report that as a blocker. Never claim visual proof without a screenshot you actually read.

## Launch

```sh
$D build              # cargo build --release + compile helpers into target/verify-tern/bin
$D launch             # opens scripts/fixture.md (copied to the run dir)
$D launch README.md   # or any Markdown file (also copied first)
```

The file is **copied** to `$RUN/doc.md` before opening, so typing and ⌘S never touch the original. `launch` prints `ready pid=<pid> window=<id> <x> <y> <w> <h>` once the window is on screen and frontmost. That line means it's usable: GPUI paints the first frame before the window is listed. The window is 1100×780 points, centered on the main display.

`$RUN` defaults to `target/verify-tern/current`. Set `TERN_VERIFY_RUN=target/verify-tern/<name>` to keep separate evidence sets or run a second instance.

Tern snapshots unsaved text to a recovery folder and restores it at the next launch. `launch` and `relaunch` point that folder at `$RUN/recovery` through `TERN_RECOVERY_DIR`, so they never read or write the real `~/Library/Application Support/Tern/Recovery`. They ignore any `TERN_RECOVERY_DIR` already in your environment. Any other way of starting Tern (the bundle through `open`, `cargo run`) uses the real folder unless you pass the variable yourself; for `open`, that means `open --env TERN_RECOVERY_DIR=…`. `launch` empties `$RUN/recovery` first, so a fresh launch never restores an earlier run's edits. `relaunch` keeps both `doc.md` and the folder.

## Doctor

```sh
$D doctor
```

This is read-only. It checks that the recorded PID is alive, is `target/release/tern`, and has an on-screen window. It also warns if the binary is older than `editor.rs`, and prints the run log. Run it first whenever a click or keystroke seems to do nothing.

## Drive

All coordinates are **points relative to the window's top-left corner**, which includes the 38 pt titlebar. `shot` resamples Retina (2×) captures down to 1×, so the pixel coordinates in a PNG are the coordinates you pass to `click`.

| Command | Effect |
| --- | --- |
| `$D click <x> <y>` | Left click. Brings Tern to the front first. |
| `$D dclick <x> <y> [count]` | Double click, or `count` clicks (3 for a triple click). Each down/up pair carries click state 1..count, 40 ms apart, so Tern sees a real multi-click. `click` twice is two single clicks. |
| `$D scroll <x> <y> <dy> [steps]` | Trackpad-style pixel scroll at a point, split into `steps` events 16 ms apart. Negative `dy` moves toward the end of the document. |
| `$D key <k> [mods]` | One key. `mods` is a comma list of `cmd,shift,alt,ctrl`. Named keys are `up down left right enter tab escape backspace`. For example `$D key / cmd` toggles the view and `$D key z cmd,shift` redoes. |
| `$D type <text>` | Types literal text. |
| `$D shot <name>` | Captures the window only to `$RUN/<name>.png` and prints the path. Read the PNG to judge it. |
| `$D text` | Prints `$RUN/doc.md`. Press `$D key s cmd` first, so it shows what Tern saved. |
| `$D crash` | Kills the recorded PID with SIGKILL, so no quit handler runs, as in a crash or force quit. |
| `$D relaunch` | Starts Tern again on the existing `$RUN/doc.md` and recovery folder, without copying the file. |
| `$D snapshots` | Lists the recovery folder: one `<session>.<n>.tern-recovery` file per unsaved document, plus each session's hidden `.lock`. |

Stable landmarks (window points, default size, outline visible):

- **Titlebar switch.** "Source" is at about (975, 18) and "Formatted" at about (1045, 18). The highlighted segment is the current mode.
- **Outline sidebar.** It's x 0–232, with entries from y ≈ 90, about 27 pt apart. A click jumps the editor to that heading. ⌘\ hides the sidebar and shifts the text column left.
- **Status bar.** The bottom 26 pt shows the word count on the left and `Ln N, Col M` on the right. Use it to read where the caret actually is. It's more reliable than seeing the blinking caret in a screenshot.
- **Text column.** It starts at x ≈ 306 with the outline visible and is at most 720 pt wide.

Find other targets by taking a `shot` first and reading coordinates off the PNG. Layout depends on the document, so don't reuse coordinates across files.

## Evidence

- Capture the **action and the result**: a shot before, then the action, then a shot after. A final screen alone doesn't prove the action caused it.
- Drive the real user path: titlebar clicks, menus, key bindings, clicks in the text. Never poke internal state.
- When the change edits text, check the **side effect** too: press ⌘S, then run `$D text` and grep for the expected line. A screenshot of edited text proves rendering. Only the saved file proves the buffer.
- Read the status bar `Ln/Col` in the shot to prove where a click landed.
- Evidence lives in `$RUN` (`target/verify-tern/...`, gitignored under `/target`) and survives `stop`. In your report, cite the PNG paths you actually read.

## Cleanup

```sh
$D stop
```

This kills only the PID recorded in `$RUN/tern.pid` and keeps every PNG, `doc.md` and `tern.log`. Never `pkill tern` or `killall`. The user often has their own Tern windows open, and those are not yours. Run `stop` after failed attempts too. `launch` refuses to start a second instance in the same run dir while one is alive.

## Isolation

Several Tern processes can run side by side (one per `TERN_VERIFY_RUN`). But keystrokes and clicks are **global macOS input**: they go to whatever is frontmost at that moment. Two agents driving at once will steal each other's focus and type into the wrong window. Drive one instance at a time. If another agent may be driving, say so instead of racing it. `key`, `type` and `click` re-focus your PID before every action, which limits but does not remove the risk. Bringing Tern to the front also captures whatever the **human** is typing at that moment. Two runs on 2026-11-30 saw stray text (`nd`, `nd`) and caret jumps that no command sent. When a shot shows text you didn't type, mark the run contaminated, `stop`, and relaunch rather than reasoning around it.

## Feature map

`features/README.md` indexes the user-facing features and how to prove each one. Cover every entry point a feature lists. A proof through one convenient path is incomplete when the map lists others.
