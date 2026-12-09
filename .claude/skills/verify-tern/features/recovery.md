# Crash recovery: autosave and restore

Tern writes each window's unsaved text to a recovery folder about 2 seconds after an edit, and again when the app quits. The next launch reopens every snapshot as an unsaved window bound to its file (or Untitled) and shows one alert. The user's file stays unchanged until they save.

## Sub-features

- An edit is snapshotted within 2 s. Steady typing still snapshots every 2 s, because later keystrokes don't restart the timer.
- A crash or force quit (SIGKILL) loses at most the last 2 s of typing.
- A quit AppKit starts itself (Dock menu Quit, logout, `NSRunningApplication.terminate`) asks about unsaved changes like ⌘Q (see `app-lifecycle.md`). Don't Save and Save leave no snapshot for that window, Cancel keeps every snapshot, and a quit that goes ahead writes a final snapshot of any window still unsaved.
- At launch, one unsaved window per snapshot, then one alert: "Tern recovered unsaved changes to “doc.md”." or "… to N documents."
- A snapshot launch can't read, lock or move stays on disk for the next launch. The alert's detail ends with "N more unsaved documents couldn’t be reopened now. Tern keeps them and tries again at the next launch." If those are the only snapshots, a Warning alert says "Tern couldn’t reopen N unsaved documents." (or "an unsaved document") with the same retry sentence. To drive it, `chmod 500 $RUN/recovery` between `crash` and `relaunch`, then `chmod 700` it and `relaunch` again to get them back.
- Opening a recovered file (Finder or the command line) activates its recovered window instead of opening a second one. That includes a window bound to a file that was deleted before the crash, and the file stays missing until the user saves.
- ⌘S, Save As, Don't Save, and closing the window remove that window's snapshot. ⌘Q with Don't Save leaves the folder empty. A save that fails or is cancelled (at the save panel or at the overwrite prompt, from ⌘S, Save As, close or quit) keeps it.
- If the file changed since the document last opened or saved it, was deleted after the last snapshot, or can't be checked at launch, the window opens unbound as "doc.md (recovered)". That includes an edit another app made before the crash, even though the snapshot was written after it. The alert says the file changed or is missing, and ⌘S opens a save panel in the file's folder instead of writing over it. A file that was already deleted when the last snapshot was taken and is still missing at launch opens bound instead (see above).
- If two crashed Terns both had doc.md unsaved, only the newer snapshot opens bound to doc.md. The older one opens as "doc.md (recovered)", and the alert says another window has newer changes to it.
- A second Tern started on the same folder while the first runs restores nothing of the first one's, and leaves its snapshots and temp files alone. Once the first one is gone, the next launch restores them.

## How to get to it (user POV)

Type, then lose the app without saving (crash, force quit, power loss). Launch Tern again.

## Driving it with tern-drive

`tern-drive` sets `TERN_RECOVERY_DIR=$RUN/recovery`, so this never touches the real folder.

```sh
$D launch                      # file-backed window on $RUN/doc.md
$D type "file edit "           # unsaved
$D key n cmd && $D type "untitled edit"
sleep 3 && $D snapshots        # two .tern-recovery files
shasum $RUN/doc.md             # the file on disk, before
$D crash                       # SIGKILL: no quit handler runs
$D relaunch                    # same doc.md, same recovery folder
$D shot recovered              # alert over the frontmost recovered window
shasum $RUN/doc.md             # unchanged
```

Return dismisses the alert without typing into the editor. The restored windows sit on top of each other, so capture the one behind with `screencapture -x -o -l <window id from winid>`. ⌘W on the Untitled window, then `$D click 550 437` (Don't Save on a 1100×780 window), removes its snapshot. ⌘S in the file-backed window writes the edit (`$D text`) and empties the folder (`$D snapshots`). For ⌘Q, Don't Save quits and leaves the folder empty.

For the AppKit quit (Dock Quit, logout), type, then send `terminate` to your own PID only. Tern shows the same unsaved-changes sheet as ⌘Q. Don't Save or Save quits and leaves the folder empty. Cancel keeps the snapshot and Tern keeps running:

```sh
osascript -l JavaScript -e "ObjC.import('AppKit'); \$.NSRunningApplication.runningApplicationWithProcessIdentifier($(cat $RUN/tern.pid)).terminate"
```

## Gotchas

- `$D stop` sends SIGTERM, which also skips the quit handlers, so unsaved edits stay in `$RUN/recovery`. `launch` clears that folder; `relaunch` keeps it.
- The alert shows after the launch paths open, on the frontmost window. `winid` lists it as a narrow window (410×304 on macOS 26).
- A restored window reuses its snapshot file and isn't rewritten until the next edit, so the file's mtime stays at the crashed session's last write.
- Besides the snapshots, the folder holds one hidden `.<session>.lock` per running Tern (and leftovers of crashed ones until the next launch). `ls -la` shows them.
- To drive the changed-file case, edit `$RUN/doc.md` from the shell between `crash` and `relaunch`.
- To drive an outside edit made before the crash, type in Tern, then edit `$RUN/doc.md` from the shell, type again and wait 3 s so a snapshot is written after the outside edit, then `crash` and `relaunch`. The window still opens as "doc.md (recovered)", and the shell's edit is on disk (`cat $RUN/doc.md`).
- For the two-process case, start a second release binary yourself with the same `TERN_RECOVERY_DIR`, record its PID, and stop only that PID. Crash both (SIGKILL your own PIDs only) with the same file unsaved to drive the one-bound-one-copy case.
