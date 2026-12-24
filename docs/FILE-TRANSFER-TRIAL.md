# File transfer: trial on two Windows computers

The part no test covers: two real Petals, a real mouse, Explorer's own Copy and
Paste, and a real network between them. Takes about 20 minutes.

**S** is the sharer, **C** controls S's window. Swap the roles afterwards if
there is time; cases marked **2 windows** or **screen** need the setup they name.

## Before you start

- Both computers run the same build, on Windows 10 or 11. Note the commit.
- On S make a folder `Trial` with a sub-folder `Sub`, a small text file and a
  file of about 200 MB. On C put a few files of any kind in a folder.
- S shares the Explorer window that shows `Trial`. C takes control of it.
- Remote control stays on "ask" (Settings > Privacy & Sharing).

## Cases

| # | Do | Expect |
|---|---|---|
| 1 | C drags one file onto the empty part of S's folder. S presses **Allow**. | One question on S naming the file, its size and the `Trial` folder. The file is in `Trial`; C reads "The sharer saved 1 file." |
| 2 | The same file again. | A second copy named `name (2).ext`. Nothing is replaced. |
| 3 | C drags three files onto `Sub`. | One question for all three; they land in `Sub`. |
| 4 | C drags a file, S presses **Deny**. Then again, and S does not answer for 30 s. | Nothing is saved. C is told "declined", then "did not answer". |
| 5 | C drags a folder. | Refused on C: "folders cannot be sent yet". |
| 6 | C selects a folder in S's window and presses Ctrl+C. Then C clicks the text file in S's window, Ctrl+C, then Ctrl+V in a folder **on C's own computer**. S presses **Allow**. | The folder: C is told folders cannot be sent yet. The file: no question at the Copy, one at the paste, and an identical file on C. |
| 7 | As 6 with the 200 MB file. While it copies, C right-clicks on its own desktop. | The menu opens at once. The copy finishes. S's window can still be controlled meanwhile. |
| 8 | As 7, but C cancels Explorer's copy window half way, then pastes again. | The second paste starts within a second or two and finishes. |
| 9 | C copies a file in S's window and presses Ctrl+V **in S's window**. | S's Explorer makes its own copy. No question. |
| 10 | C drops the 200 MB file; while it is being sent, S stops remote control. | The transfer stops within a second. No part of the file is left in `Trial`. |
| 11 | S turns on **Free file transfer** (top right of the meeting window). C repeats 1 and 6. S turns it off, C repeats 1. | No questions while it is amber; a question again afterwards. |
| 12 | **2 windows:** S shares two folders and C controls both. C drops a file on one. | The file is in that folder only, and S was asked once. |
| 13 | C drops a file and, while S's question is open above the shared window, clicks **Allow** through the remote window. | Nothing happens: only S can answer. |
| 14 | **screen:** S shares the whole screen. C repeats 1, 6 and 13, and drops a file on S's desktop. | As above; the last file is on S's desktop. |

Cases 11 and 14 (copying from a shared screen) need the free transfer and
shared desktop branches; 12 and 13 fail on builds without the hardening
branches. On an older build, note the result and go on.

## If something goes wrong

Write down the case, the time and what each side showed, and keep
the `petal.log` files in `%APPDATA%\Petal\logs` from **both** computers. This prints the
relevant part (it holds counts and reasons, no file names; it does not look into
older logs already packed as `.gz`):

```powershell
Select-String -Path "$env:APPDATA\Petal\logs\petal.log*" -Pattern "file-transfer", "copy (request )?for window" | Select-Object -Last 60 | ForEach-Object Line
```

| Last line in the log | Meaning |
|---|---|
| `asking the sharer` on S, nothing after it | S never saw or never answered the question |
| `drop target ... downloads` | The folder under the drop was not recognized; the file is in `Downloads\Petal` |
| `no answer to a drop request` on C | S runs an older Petal, or left |
| `paste read failed: timed-out` on C | The connection stalled, or nobody answered |
| `file-list-on-non-windows-host` on S | S is not on Windows; copying files from it is not supported |
| `copy for window ... failed: shortcut-not-delivered` on S, alone or with `unsupported UIA text provider` | A build without the rename-box fix: a second click on the file's name had opened Explorer's rename box, where Petal refuses keys. S presses Esc, or C clicks an empty part of the folder; then C clicks the file's row beside its name. With the fix, Copy in the rename box of a shared window copies the name |
| `copy for window ... failed: clipboard-unavailable` on S, or no line about the copy on S at all | On older builds: nothing had been copied since sign-in, on S in the first case, on C in the second. Copy any text once on both computers and try again |
