# App lifecycle: Finder open, reopen and quit

Tern as a macOS app: opening Markdown files from Finder or `open`, the Dock reopen, and the unsaved-changes prompt on ⌘Q.

## Sub-features

- Launching with a file opens exactly that file, with no extra Untitled window.
- Opening a file that is already open brings its window forward and opens no duplicate.
- With no windows left, reopening the app (Dock click or `open -a`) opens an Untitled window.
- ⌘Q asks about each dirty document in turn. Cancel aborts the quit, Don't Save discards, and Save writes the file before quitting. A second ⌘Q while a sheet is up adds no second sheet.
- Tern appears in Finder's Open With menu for `.md` files and uses the tern icon.

## How to get to it (user POV)

Double-click a `.md` file in Finder or use Open With › Tern. Click the Dock icon. Press ⌘Q or choose Tern › Quit Tern.

## Driving it with tern-drive

This path needs the bundle, not `$D launch`. Build it with `script/bundle-mac`, then launch through LaunchServices and record the PID yourself so `$D` can drive it:

```sh
R=$PWD/target/verify-tern/bundle; export TERN_VERIFY_RUN=$R TERN_RECOVERY_DIR=$R/recovery; mkdir -p $R
rm -rf $R/recovery
printf '# A\n' > "$R/a b é.md"; printf '# B\n' > $R/b.md
T="$PWD/target/release/Tern.app/Contents/MacOS/tern"
pgrep -f "$T" && echo "STOP: a bundle instance is already running and is not yours"
open --env TERN_RECOVERY_DIR=$R/recovery -a $PWD/target/release/Tern.app "$R/a b é.md"; sleep 3
[ "$(pgrep -f "$T" | wc -l)" -eq 1 ] && pgrep -f "$T" > $R/tern.pid
target/verify-tern/bin/winid "$(cat $R/tern.pid)"     # one line: one window
open -a $PWD/target/release/Tern.app $R/b.md            # second window
open -a $PWD/target/release/Tern.app "$R/a b é.md"      # still two windows
$D type X && $D key q cmd                               # sheet appears
target/verify-tern/bin/winid "$(cat $R/tern.pid)"       # a 260x222 line is the sheet
```

The sheet's buttons sit at window-relative (550, 403) Save, (550, 437) Don't Save and (550, 471) Cancel on a 1100×780 window. Add the window's global origin and pass the result to `target/verify-tern/bin/click`. Proof is `pgrep` (running or not) plus the file contents on disk.

Check Open With registration without clicking Finder:

```sh
swift -e 'import AppKit; for a in NSWorkspace.shared.urlsForApplications(toOpen: URL(fileURLWithPath: "README.md")) { print(a.path) }' | grep Tern
```

## Gotchas

- `open` starts the bundle with launchd's environment, not your shell's. Pass `--env TERN_RECOVERY_DIR=…` on the launch that starts the process, or the bundle uses the real `~/Library/Application Support/Tern/Recovery`: it reopens the user's own unsaved drafts and writes test text there. Later `open -a` calls that reach the running instance need no `--env`.

- `$D doctor` accepts the bundle binary as well as `target/release/tern`.
- Record the PID only when exactly one bundle instance is running and none was running before `open -a`. Otherwise the PID may not be yours. `$D stop` kills only that PID and also clears a stale `tern.pid` after a quit.
- Dock-menu Quit and logout quit **without** the prompt. gpui has no `applicationShouldTerminate:` hook (see `docs/ARCHITECTURE.md`). That is a known gap, not a regression.
- Open With registration was checked by the LaunchServices query above on 2026-12-01. Nobody has looked at the Finder menu or the Dock icon on screen yet, and no script clicks Finder menus.
