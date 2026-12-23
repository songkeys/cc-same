# Changelog

What changed in each version of CC Same. The app shows these notes after it updates, and under
Settings › Updates.

## 0.1.16 - 2026-12-23

### Changed

- **Organizations of one login stay in step while Claude is open.** Claude shows one organization at
  a time, but CC Same took every organization of the login for open, and caught them up only once you
  switched accounts or quit Claude. Now only the one Claude shows waits.
- **Removing an account can remove its sessions, too.** The question before it has a box for that,
  ticked at first. The sessions go to CC Same's trash for 30 days, the other accounts keep their
  copies, and you see how many sessions only this account has. Untick it to only forget the
  sign-in. Accounts that Claude was never seen signed in to can be removed as well. On the command
  line: `cc-same remove`, with `--keep-sessions` to leave them.

### Fixed

- **Scheduled tasks could disappear from every account.** When an account's session folder had been
  deleted and Claude signed in to it again, it began with an empty task list, and CC Same took that
  for deleted tasks. Such an account starts over now, like a new one.
- **The last account showed as open while Claude waited for a sign-in.** After Sign In to Another
  Account…, its row still said "Open in Claude". Now it has its Switch button.

## 0.1.15 - 2026-12-23

### Added

- **Account switching on Linux.** With Anthropic's Claude Desktop for Linux, the window, the tray
  menu and `cc-same switch` now switch accounts as they do on a Mac. Claude for Linux doesn't ask
  before it quits, so finish what it is working on first.

### Fixed

- **The background agent used the CPU with nothing to do.** It read the time of every session file
  every 2 seconds and compared all of them once a minute: up to 6% of a core on a Mac and 28% on a
  Windows PC, more with more sessions. It now goes by the times of the folders, and looks less often
  while Claude is closed: under 1% in the same tests. The app looks less often, too, while only its
  tray icon is there.
- **Windows: CC Same went by an old Claude log.** Claude now writes its log to
  `%LOCALAPPDATA%\Claude\logs` and leaves the earlier one in its data folder. CC Same still read
  that one, so it could take an account from months ago for the one Claude has open, and leave that
  account's copies behind for as long as Claude ran. It goes by the newest log now.
- **Windows: background sync set up from inside Claude was gone after a restart.** What a Claude
  Code session in Claude Desktop sets to start at login stays inside Claude's own app package.
  `cc-same install` said that background sync was on, and Windows never started it again. `install`
  and `uninstall` now stop there and say where to run them instead.
- **Windows: a script that ran `cc-same install` could wait forever.** The background agent held on
  to the pipe the script reads the output from, for as long as it ran. It no longer gets that pipe.
- **A state file that could not be read was replaced with an empty one.** CC Same then no longer
  knew what it had synced. It leaves the file alone now, writes nothing, and names the file.
- **A crash in the middle of an account switch could lose a sign-in.** Each step is now noted
  before it is made, so an interrupted switch can be undone.
- **Switching accounts stopped Claude in the middle of its work.** Since about November Claude no
  longer asks when it is told to quit the way CC Same did. CC Same now asks it the way the Dock
  does, so with work in progress Claude asks first again, and can finish before the switch.
- **Security fixes** in the TLS library the app checks for updates with (rustls 0.23.46).

## 0.1.14 - 2026-11-23

### Fixed

- **Memory use kept growing.** The app and the background agent kept every version of a
  session's record they had read, and Claude saves a session in use every few seconds: after a
  couple of weeks each of them held more than 1 GB. They now keep one version of each session,
  and one copy for the accounts whose copies are the same.

## 0.1.13 - 2026-11-03

### Changed

- **Switching opens Claude.** Switching from the window or the menu bar restarted Claude only when
  it was open: with Claude closed, it changed the sign-in and left Claude closed. Now Claude opens
  on the new account either way. `cc-same switch` still leaves a closed Claude closed.

### Fixed

- **macOS: switching accounts could stop at "Switching…".** CC Same waited for every program in
  Claude's app to exit, and Claude's crash reporter can keep running after Claude quits. Claude
  closed, nothing happened for a minute, then the switch gave up and left Claude closed. CC Same
  now waits for Claude and its helpers only, and a switch that fails after Claude quit opens
  Claude again. Claude's updater went unnoticed too; a switch now waits for an update to finish
  before touching Claude's files.

## 0.1.12 - 2026-10-28

### Changed

- **macOS: the Dock icon goes with the window.** CC Same used to stay in the Dock for as long as
  it ran, even when all you used was its menu bar icon. Now it's in the Dock while its window is
  open and leaves when you close it, and at login it starts in the menu bar alone. To keep it in
  the Dock, turn on **Always show in the Dock** in Settings.

## 0.1.11 - 2026-10-27

### Fixed

- **SSH sessions could reconnect to another account's Claude.** A Code session over SSH leaves
  Claude running on the host, signed in to the account that started it. CC Same copied the link
  to that process along with the session, so after a switch another account could pick it up
  and use the first account's plan. Each account now keeps its own; the conversation still
  carries over, and the other account starts a process of its own on the host.
- **Windows: no sessions with Claude Desktop 3 from the Store.** Desktop 3 moves a Store build's
  data to `%LOCALAPPDATA%\Claude-Data`, where CC Same didn't look, so it found no sessions and
  stopped syncing. It looks there now, and in the older folder of either of Desktop's Store
  packages.
- **Windows: the Settings button didn't open Settings.** Windows took a click on it for the start
  of dragging the window, so only Ctrl+, worked.

## 0.1.10 - 2026-10-05

### Added

- **Name an account**: point at it in the window and click the pencil beside its name (or
  right-click it and choose **Name…**). The list then shows that name instead of the email, or
  instead of the ID of an account whose email CC Same can't find; a name given with
  `cc-same alias` now shows the same way, rather than in a tag beside the email. Names can use
  letters of any script, like 工作 (up to 24 characters), and the command line takes them too.

### Removed

- **Cowork sync.** From October 6, 2026, new Cowork tasks on Pro and Max plans run in the cloud,
  where each account keeps its own and CC Same can't reach them, so the experimental option is
  gone from Settings and from `cc-same config`. Cowork sessions copied earlier stay where they are,
  and Code sessions sync as before.

### Fixed

- **Plan usage could look up to date when it wasn't.** Claude checks an account's plan every 15
  minutes while it runs, but since Desktop 2.19675 Anthropic can pause those checks until Claude's
  menu in the menu bar (or system tray) has been opened in the last day, so a reading could be a
  day old. A reading older than half an hour now shows its age, in the window and in the menu bar.
  For the account Claude is signed in to, a 5-hour reading that old shows as unknown, and pointing
  at it tells you how to have Claude check again.

## 0.1.9 - 2026-10-01

### Changed

- **Your accounts are a numbered list, the way claude-swap keeps them.** An account joins by
  itself the first time Claude signs in to it, and keeps its number. In the menu bar, Switch
  Account starts with **Next Account**, which goes round the list; an account's menu in the window
  (right-click) leaves it out of that, or removes it from the list. The command line follows
  claude-swap too: `cc-same switch` goes to the next account, `cc-same switch 2` or
  `cc-same switch work` to one (aliases come from `cc-same alias`), and `--strategy best` to the
  one with the most of its plan left; `add`, `remove`, `disable`, `enable`, `move` and
  `accounts --json` are new. `sign-in` and `forget` still work.

### Added

- **Plan usage beside each account**: the 5-hour and weekly windows, as Claude last read them.
  CC Same reads them from Claude's own record and asks Anthropic nothing, so an account's numbers
  are as fresh as the last time Claude used it.

### Fixed

- **A switch could hang on “Restarting Claude…”.** When Claude has work in progress, it asks
  before it quits (“Claude is still working”). Choosing Cancel there left CC Same waiting for a
  minute, and choosing Wait for Claude made it give up while Claude went on to quit later, still
  signed in to the same account and not reopened. CC Same now follows the answer: while Claude
  asks, it says so and offers **Stop Waiting**; when the answer is to wait, it waits for the work
  to finish and then switches.

## 0.1.8 - 2026-10-01

### Fixed

- **A cleared conversation could come back.** If you cleared a conversation and didn't write in
  it again, say you cleared it and then archived it, CC Same mistook the cleared session for a
  damaged one and kept the copy from before the clear. Your other accounts kept the old
  conversation, the window said an update would land when you switch accounts or quit Claude, and
  that update gave the account you had cleared it in the old conversation back too, unarchived if
  you had archived it. A cleared conversation now reaches every account like any other change.

## 0.1.7 - 2026-09-30

### Fixed

- **Switch Account was missing from the menu bar.** The menu is built when the app starts, before
  it has read your accounts, and it added Switch Account only if it already knew then that switching
  works here, so it never did. On macOS it is now always there; the accounts fill in once they are
  read.

## 0.1.6 - 2026-09-30

### Changed

- **Switch Account in the menu bar lists every account, and asks first.** It used to list only the
  accounts CC Same had kept a sign-in for, so until your first switch it showed just the account in
  use. Now every account is there. Choosing one asks before Claude restarts, since a menu item is
  easy to hit by mistake; an account whose sign-in isn't kept yet offers to sign in to it instead.

## 0.1.5 - 2026-09-30

### Fixed

- **An account showed up once per organization**, the same email on two rows, and every row said
  “Open in Claude”. Claude keeps a session list for each organization an account is used in, and
  signing in to one account after another can leave an empty list in the other account’s
  organization. The window now shows each account once, reporting the list Claude shows for it,
  and marks only the account Claude is signed in to as open. CC Same still keeps every list the
  same. `cc-same doctor` also names only that account as open.
- **Updates to an account could wait until Claude restarted** when Claude had been open for a few
  days. CC Same read only the end of Claude’s log to see which account is in use, and could fall
  back to an older log’s line about another account. It now reads the whole log.

## 0.1.4 - 2026-09-30

### Fixed

- **Background sync stopped after updating** on macOS, with “launchctl bootstrap failed: 5:
  Input/output error”. After an update the app restarts the background agent: it now restarts it
  in place, waits for launchd to let go of the old one when it has to load it again, and retries.
  An agent that is switched on but not loaded is set up again by itself when the app opens, and a
  failure there no longer shows an error: the background switch says how it stands.

## 0.1.3 - 2026-09-29

### New

- **Switch accounts in one click** (macOS). Each account in the window has **Switch**, and the menu
  bar has **Switch Account**: Claude restarts signed in to the other account, without signing out
  of either. CC Same keeps each account’s sign-in on this Mac, as Claude stored it, and trades them
  while Claude restarts. To add an account, **Sign in** (or **+**) restarts Claude on its sign-in
  page; the account you were using stays one click away. On the command line: `cc-same accounts`,
  `cc-same switch`, `cc-same sign-in` and `cc-same forget`.

### Fixed

- **Check for Updates… in the app menu opened a second window.** It now brings the one window
  forward.
- **Messages shown while Settings is open** were pushed off the left edge of the window. They now
  appear centered at the bottom, over the settings.

## 0.1.2 - 2026-09-29

### Fixed

- **Background sync on macOS never started.** The switch stayed at “starting…” and then said “On,
  but not running”. The app set the agent up as a copy of its own program, and macOS refuses to run
  that program outside the app. The agent now runs the app’s program where it is, and an agent set
  up by 0.1.0 or 0.1.1 is set up again the next time the app opens. Run from a disk image, the app
  first asks to be moved to the Applications folder.
- **System Settings lists the background item as CC Same**, with its icon. 0.1.1 meant to, but
  the copy stood in the way.

## 0.1.1 - 2026-09-29

### New

- **Updates inside the app.** CC Same looks for a new version on GitHub once a day, downloads it in
  the background, checks it, and installs it when its window is closed or it quits. **Update** in
  the window installs it right away. Settings › Updates turns either off and shows what changed in
  each version.
- **Check for Updates…** in the menu bar / tray menu and in the app menu.

### Fixed

- **No false alarm about transcripts.** Since Claude Code 2.1.248, the transcripts of Claude Desktop
  sessions are kept at any age unless a setting limits them. CC Same now reads the settings that
  apply (yours, your organization’s, and which Claude Code you have) and warns only when a
  transcript would really be deleted. **Keep them** can be undone from Settings, and
  `cc-same retention` explains the same, with `--keep` and `--undo`.
- **“On, but not running” right after switching on.** The background switch now says the agent is
  starting, and the agent checks in every 15 seconds, even during a long sync.
- **The background item in System Settings** is listed as CC Same, with its icon, instead of under
  the name on the developer’s certificate. The background agent is updated along with the app.

## 0.1.0 - 2026-09-29

The first release: keep Claude Desktop’s local sessions identical across all your accounts. Sign
out, sign in with another account, and everything is still there.

- Every account's local Code sessions stay in step: titles, archive state, deletions, scheduled
  tasks and task suggestions. Local Cowork sessions are optional (experimental).
- The index Claude Desktop has loaded is never touched. CC Same mirrors it to the other accounts,
  and catches up the one you left after you switch accounts or quit.
- Snapshots before the first change and at most hourly afterwards, restorable from Settings or with
  `cc-same restore`. Anything removed or replaced goes to a trash folder for 30 days.
- A small app with a menu bar / tray icon and an optional quiet start at login, in light and dark,
  and in 10 languages.
- A command-line tool on the same engine: `doctor`, `plan`, `sync`, `install`, `restore` and more.
