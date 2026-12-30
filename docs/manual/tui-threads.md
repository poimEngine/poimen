# Working with threads in the TUI

From a terminal, press `Ctrl+\` to enter navigation mode, then `C` to open conversations. Press `Enter` to open a thread or `n` to start one in the current terminal directory.

## Find an action

Press `F1` while reading or writing to see thread actions and a summary of pending requests, queued messages and the working directory. Type a few words, select an action with the arrow keys and press `Enter`. Press `Esc` to go back.

| Goal | Keys |
| --- | --- |
| Switch between Terminal and Chat | Press `Tab` while reading or composing a message. |
| Find an earlier turn | Press `/` while reading, type a phrase, then press `Enter` to jump to the selected result. |
| Copy a message | Press `y` on the message. Your terminal must support OSC 52. |
| Reply with a quote | Press `R` to insert up to 2,048 characters into your draft. Edit before sending. |
| Check permissions, pending requests or the queue | Press `M`, `a` or `Q` while reading. |
| Check usage or a usage limit | Press `U` for usage or `L` for a limit that stopped the thread. |
| Review changes or fork a turn | Press `d` to review the changes or `f` to fork from the selected turn. |
| Rename the thread | Press `r` while reading, type the title and press `Enter`. |
| Close the agent | Press `X` and review the consequences. Only `y` confirms. |

Threads open in Terminal view. Both views share the same history, draft, provider, queue and pending approvals. Each remembers its own reading position. Switching views keeps the agent running and opens no shell. In a permission request, `Tab` moves between choices.

Search shows one preview per loaded turn, newest first. Selecting a result expands a matching tool when needed. Press `Esc` to cancel without moving. Reopen search to include newer turns. Use `poimen thread read T` for text beyond the 2 MiB retained in the TUI.

Press `Esc` to leave the editor and keep your draft, then `Esc` again to return to the thread list. Closing the agent with `X` interrupts the current turn and cancels scheduled continuation. The history remains available, but a new agent starts without the previous agent's memory.

## Attach a file

1. Press `Ctrl+O` while reading or writing. Filter the list, paste a relative path or enter a folder with `Enter`. Use `../` to move up within the thread directory.
2. Select a file with `Enter`. To complete a path in your draft, type a prefix such as `@docs/rep` and press `Ctrl+O`. Choosing a file completes the mention and attaches it. Typing or pasting a mention alone leaves it as text.
3. Repeat `Ctrl+O` to add another file or select a `[-] Remove` row to remove one. Poimen keeps a snapshot in memory. To include later edits, remove the file and select it again.
4. Write your message and press `Enter` to review names and sizes. Press `y` to upload and send, `Esc` to keep editing or `Delete` to remove all attachments from the draft. Mid-turn corrections with `Ctrl+T` accept text only.

The picker accepts regular files inside the thread directory and rejects symbolic links. It scans up to 1,024 entries per directory and omits hidden names. You can type a relative path for an unlisted file. The limits are 16 files, 512 KiB per file and 704 KiB in total. Provider support and encoded message limits also apply.

If delivery fails, the draft recovers its text and attachments. Retrying unchanged reuses the request ID. If the daemon lacks attachment support, the TUI reports the error and keeps the draft.

## Workspace actions and status

Press `Ctrl+b` then `Space` from a terminal, or `F1` in navigation mode. Search for `backlog`, `runs`, `events`, `attention`, `search history` or `resize`.

With `tui.show_footer` enabled, a terminal of at least 40 columns and 20 rows shows live terminal sessions across workspaces, unique main process IDs and reported RAM. A question mark indicates missing data. A sum followed by `+ ?` is partial. The open thread appears separately and counts once across both views. Search for `memory` for a per-session breakdown.
