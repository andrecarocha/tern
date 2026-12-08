# Menus: app, Window and Help

The standard macOS menus. The Tern menu has About Tern, Services, Hide Tern (⌘H), Hide Others (⌥⌘H), Show All and Quit Tern (⌘Q). The Window menu has Minimize (⌘M), Zoom and the list of open windows, which AppKit fills in. The Help menu has Tern Help (⌘?), which opens the README in the browser. ⌃⌘F toggles full screen.

## Sub-features

- Every item shows its shortcut in the menu, except Tern Help. macOS does not show ⌘? next to Tern Help in the Help menu. A plain AppKit app behaves the same, so this is macOS, not GPUI. The key still works.
- About Tern shows one sheet with the version on the frontmost Tern window. A second About while it is up adds no second sheet. It brings forward the window that has the sheet, even when another Tern window is in front.
- ⌘W stays enabled while About is up. If that window closes, the next About shows a new sheet.
- ⌘M minimizes the frontmost window. ⌃⌘F enters and leaves full screen.

## Never trigger during verification

Hide Others (⌥⌘H), Show All, and Tern Help (⌘?) act outside Tern. They hide or show the human's other apps, or open a browser. Prove them from the menu dump and the unit tests (`help_opens_the_readme`, `cmd_question_mark_opens_help`, `menu_bar_has_standard_app_window_and_help_menus`). Delete any screenshot that shows anything outside Tern before you cite the run.

## How to get to it (user POV)

Click Tern, Window or Help in the menu bar, or press the shortcut.

## Driving it with tern-drive

Take the dump right after launch, before you open any menu. The menu dump reads every item, its key equivalent and whether it is enabled, through Accessibility. It brings Tern to the front, opens no menu and triggers nothing. `enabled=` only means something while Tern is frontmost, because Minimize, Zoom and the other window actions are disabled when no Tern window is main:

```sh
PID=$(cat "${TERN_VERIFY_RUN:-target/verify-tern/current}/tern.pid")
osascript -e "tell application \"System Events\" to tell (first process whose unix id is $PID)
set frontmost to true
set out to \"\"
repeat with m in menu bar items of menu bar 1
  set out to out & \"## \" & (name of m) & linefeed
  try
    repeat with mi in menu items of menu 1 of m
      set nm to name of mi
      if nm is missing value then set nm to \"---\"
      set ch to \"\"
      try
        set ch to value of attribute \"AXMenuItemCmdChar\" of mi
      end try
      set md to \"\"
      try
        set md to value of attribute \"AXMenuItemCmdModifiers\" of mi
      end try
      set out to out & \"  \" & nm & \" | \" & ch & \" | mods=\" & md & \" | enabled=\" & (enabled of mi) & linefeed
    end repeat
  end try
end repeat
return out
end tell"
```

`mods` is the AX modifier mask: 0 is ⌘ alone, 1 adds ⇧, 2 adds ⌥, 4 adds ⌃. Hide Others reads `H | mods=2`. Tern Help reads `? | mods=0`, but only in a dump taken right after launch, before any menu is opened. Once the Help menu has been opened, macOS clears the key from what Accessibility reports, and the dump shows `missing value` for Tern Help.

Click one menu item without a keystroke:

```sh
osascript -e "tell application \"System Events\" to tell (first process whose unix id is $PID)
set frontmost to true
click menu item \"About Tern\" of menu 1 of menu bar item \"Tern\" of menu bar 1
end tell"
```

About cases, each with a shot before and after:

1. About, then About again. `target/verify-tern/bin/winid $PID` lists one 410x320 sheet line. Press `$D key enter` to dismiss it.
2. About, then `$D key w cmd` while it is up. The window closes. About again opens an Untitled window with a new sheet.
3. About on window A, then File › New (clicked through System Events) so window B is in front. About again brings A forward with its sheet and adds no sheet to B.

## Gotchas

- The About handler waits one turn before showing the sheet, so take the after shot about a second later.
- If a menu click fails, check the `##` lines of the dump for the menu title System Events sees.
- File › New opens the second window at the same centered frame, so it fully covers the first.
