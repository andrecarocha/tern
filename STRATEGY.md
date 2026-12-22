# Tern Strategy

## Vision

<!-- vision: author-approved 2026-12-21 -->

`tern` exists so that Markdown files on a Mac open instantly, read like finished pages, and can be edited right there without being put at risk.
It serves people who write in Markdown files they own, in folders that git, sync clients, coding agents, Obsidian or a static site generator also touch.
It owns exactly one thing: the window in which Markdown files, alone or in a folder, are read and edited.

### The files belong to the user

The file on disk is the document, and Tern is one of several programs allowed to change it.
When another program changes a file that has no unsaved edits, Tern shows the new text at once, keeps the scroll position and keeps the old text in undo.
When there are unsaved edits, Tern never replaces the other program's write without asking first.
A save keeps the file's identity: symlinks, hard links, permissions, tags, extended attributes and creation date survive it.
Metadata that cannot be kept, or that the new text makes wrong, never blocks saving the text.
A failed save leaves either the old text in the file or the full new text in a copy that the error names.
Closing, quitting and logging out never discard unsaved text without asking, and a crash or power cut costs at most the last few seconds.
Tern changes source only through what the user types or clicks, a command they invoke, or an agent edit they accept or have trusted that agent to make.
A command may tidy the block it acts on, as Tab does when it realigns a table, and it leaves text outside that block, the selection or the matches alone.
A command that writes to other files, as renaming a note does when it rewrites the links to it, lists every file it will change and asks once before it starts.
Saved notes live only in the files: recovery snapshots cover unsaved text, and a folder's index of links and backlinks is a cache that can be rebuilt.
A destructive choice is never the default button.

### Formatted is a place to write

Formatted and Source are two views of the same buffer, and both are fully editable.
Formatted hides markup everywhere except the block being edited, which shows its Markdown.
Front matter is the one exception: it is edited through a form, and Source still shows the YAML.
The form changes only the value the user edited, and key order and comments survive.
Any Markdown rendered in the window goes through the editor itself, so a separate read-only preview is refused.
What Formatted shows matches what a CommonMark and GFM parser says the text means, except for wikilinks and leading front matter, which Tern reads itself.
An exported PDF matches Formatted in text, structure and styling, by whatever route produces it, and a route that cannot match it is refused.

### Cost follows the screen, not the file

Tern lays out and paints only what is visible.
New work proportional to document size stays off the per-keystroke and per-frame paths.
Typing never waits on disk, on search, on a folder index or, in a large file, on a word count.
Colors may lag an edit for a moment, but what Formatted hides and where a click lands are never based on a stale parse.
A performance change states what was measured, before and after.

### It behaves like a Mac app

Menus, shortcuts, dialogs, input methods and window states follow macOS conventions before Tern invents its own.
The window is drawn natively, with no web view on screen and no Electron.
The default appearance follows the system in light and dark, and users can load themes that change colors, fonts, sizes and column width.
When the UI framework lacks a system behavior that protects the user's text or lets someone use the app at all, Tern bridges to macOS itself, even with a large amount of unsafe code.
A bridge stays isolated and is deleted once the framework catches up; a gap that only affects looks is documented and waits.

### Behavior is proven, not asserted

Anything that can be described without pixels lives in `tern_core` with a test.
A visible change is checked in the real running app, and a bug fix comes with a test that fails without it.
A fix for text loss is the exception: it can merge on a careful reading, and the missing test is still owed.
That exception holds even while earlier tests are owed.
A change states what it leaves out and what was not verified.

### Scope

Tern is not a publishing tool and not a general code editor.
macOS comes first in design, and a Linux port with a committed maintainer is welcome as long as it does not dilute the Mac experience.
Once a platform is supported, the main branch keeps building on it, and a Mac release does not ship by breaking it.
Tern has no server: no account, no telemetry and no crash reporting, not even opt-in.
The one request Tern makes on its own is a check for a new version, at most once a day, against a static file on a public host.
That check is on by default, offers the update rather than installing it, and sends nothing beyond an ordinary web request.
A coding agent on the same machine may read the open document and selection and propose edits through a local connection; Tern calls no model and stores no key.
The user reviews each proposal, or trusts one agent to edit without review until the window closes; either way each edit is one undo step, and an unreviewed edit is also highlighted.
The roadmap is a guide, and a roadmap entry does not by itself make a change aligned.

A change aligns when it fits the sections above, helps people open, read, edit, link, export or save their Markdown files or brings that to more of them, and arrives with the proof those sections ask for.
A change should be resisted when it adds a way to lose text, changes source outside the rules above, makes typing wait on work the cost section rules out, splits reading from editing, or needs a server that Tern runs.
