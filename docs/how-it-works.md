# How CC Same works

## Where Claude Desktop keeps your sessions

Claude Desktop (macOS and Windows; unofficial builds on Linux) keeps one index of local Code
sessions per **account and organization**:

```
<Claude data>/claude-code-sessions/<account-id>/<org-id>/
    local_<uuid>.json          one session: title, cwd, model, archive state, …
    deleted_<id>               "this session was deleted at <ms>" (id = session or transcript id)
    archived-sessions.idx      load-order hint: {"v":1,"archived":[…]}
    scheduled-tasks.json       Code scheduled tasks
    backlog/tasks.json         task suggestions
```

`<Claude data>` is `~/Library/Application Support/Claude` on macOS, `%APPDATA%\Claude` on
Windows, and `~/.config/Claude` on Linux. A Store build of Desktop 3 or later keeps it in
`%LOCALAPPDATA%\Claude-Data\<package family>` (it moves it there from
`%LOCALAPPDATA%\Packages\<package family>\LocalCache\Roaming\Claude`, where older versions kept
it); CC Same uses whichever of these Desktop wrote to last.

An account gets a folder for every organization it is used in. Signing in to another account can
leave an empty one behind as well: Desktop opens the new account with the organization it
remembered from the previous one (its `lastActiveOrg`), and moves to the right organization a moment
later. CC Same keeps every folder the same, and the app shows one row per account.

The conversations themselves are Claude Code transcripts in `~/.claude/projects/<project>/<id>.jsonl`,
shared by every account. A session record points at its transcript through `cliSessionId`.

Desktop reads the index of the account it signs in to, **only when that account loads**. So after
an account switch the sidebar is empty although every transcript is still on disk. It has been
reported since April 2026 ([anthropics/claude-code#48511](https://github.com/anthropics/claude-code/issues/48511),
closed as not planned; [#74662](https://github.com/anthropics/claude-code/issues/74662)), and it still
reproduces on Desktop 2.9939.2.

## Why not symlink the folders together

"Merge the folders, then symlink every account's folder to one of them" looks like the simplest fix,
and several tools do it. On current Desktop it breaks saving:

- Before writing a session, Desktop makes sure its storage folder exists with a hardened
  `mkdir`, which ends with `open(dir, O_RDONLY|O_DIRECTORY|O_NOFOLLOW)`.
- If the folder is a symlink, that `open` fails (`ENOTDIR` on macOS).
- The save routine catches the error, writes `Failed to save session …` to its log, and carries on.
  The session stays in memory and is gone after a restart.

Desktop also refuses (or warns about) files with more than one hard link, so hard links are out too.
Every account's index therefore has to stay a real folder with real files, and keeping them
identical means copying. `cc-same fix-symlinks` turns symlinked folders left by other tools
back into real ones.

## One writer at a time

Copying between folders that Desktop also writes would race it, except that Desktop only ever writes
**one** of them: the account it has loaded. CC Same builds on that:

1. It works out which account Desktop has loaded, from the newest
   `[LocalSessionManager] Initialization succeeded — accountId=…, orgId=…` line in Desktop's
   `main.log`, and `lastKnownAccountUuid` in its `config.json`. If Desktop is running but neither
   can be read, every index counts as loaded. What the app calls open is narrower: the account
   in `lastKnownAccountUuid`, since the newest log line can predate the last sign-in.
2. It never modifies an index Desktop has loaded. It copies that index's changes to all the
   others as they happen.
3. After you switch accounts or quit, the index you left is caught up. A just-left account stays
   read-only for 30 seconds while Desktop flushes it.
4. An index CC Same has never seen (an account signing in for the first time, or every account
   on the very first run) is the one exception: sessions it lacks can be added while it is loaded,
   because nothing in it is overwritten. Desktop shows them after one restart, and the app tells
   you when that is needed.

## Deciding what each index should contain

For every session:

- **Newest wins.** The copy with the newest file modification time wins, ties going to the
  greatest partition key, so every run agrees. Copies keep the source's mtime, so a copy never
  looks newer than what it was copied from, and nothing ping-pongs.
- **Healthy beats damaged.** If the newest copy lost its transcript link (`cliSessionId` gone or
  `transcriptUnavailable`) while an older copy points at a transcript that is still on disk, the
  older copy wins. Clearing or rewinding a conversation is not damage: Desktop first lists the
  transcript it moves off in `priorCliSessionIds` (clearing can also keep it in
  `preClearCliSessionId`), so a newest copy that left the older copy's transcript behind still
  wins. A transcript Desktop could not resume is dropped without that trace.
- **Deletions.** A `deleted_<session id>` marker newer than the session's newest copy means the
  session was deleted after its last change. It is moved to the trash everywhere, and the markers
  are copied everywhere, which also stops Desktop's importer from offering the session again. A
  session newer than its marker has come back, so the stale markers go to the trash, as Desktop
  does itself when a session returns.
- **Account-bound fields stay home.** These are never copied:
  - `remoteMcpServersConfig`, `enabledMcpTools` and `withheldConnectorHosts`: the organization's
    connectors.
  - `bridgeSessionId(s)`, `steeredByRemoteClient` and `remoteControl*`: Remote Control mirrors are
    server sessions owned by an account.
  - `publishedArtifacts`.
  - `isStarred`: pins are star-synced with each account's server settings.
  - `sshRemoteProcessId` and `sshReattach`: a session over SSH leaves Claude running on the host,
    signed in to the account that started it. Another account starts a process of its own there
    and carries on from the same transcript (`sshRemoteTranscriptPath` travels).

  Each account keeps its own values, and a new copy starts without them. Desktop reads all of
  these with defaults, so absent is safe. `remoteMcpServersConfig` is typically about 97% of a
  record, so the engine keeps only the portable part in memory and reads the target's own fields
  back at write time.
- **Collection files.** `scheduled-tasks.json` and `backlog/tasks.json` get a three-way merge
  against what each account had at the last sync. Lists of objects with an `id` merge item by item.
  An account's edits since its last sync win; an account that has never been synced can add items
  but not remove any; an item removed from the group stays removed. Desktop's indentation is kept.
- **Archive hint.** `archived-sessions.idx` is regenerated byte-for-byte the way Desktop writes it.

## Writing safely

- **Snapshots.** Before its first change, CC Same takes a baseline snapshot of every index and
  keeps it forever. After that it snapshots at most hourly and keeps the 20 newest. Each snapshot
  is a copy-on-write clone (APFS, Btrfs/XFS, ReFS; a plain copy elsewhere). `restore` puts a
  snapshot back (Claude must be closed) after taking a `pre-restore` snapshot.
- **Nothing is deleted.** Removed or replaced files go to `<state>/trash/<time>/…` for 30 days.
- **Atomic writes.** Every write goes to a temporary file in the same folder, is fsynced, gets its
  mtime, and is renamed into place. New files use a no-clobber rename, so a file Desktop created
  meanwhile is never overwritten. An existing file is only rewritten if its mtime still matches
  what was planned.
- **Hands off the unexpected.** Symlinks are never followed. Records whose `sessionId` does not
  match their file name, or that cannot be parsed, are left alone.
- **One run at a time**, via an exclusive lock (`flock` / `LockFileEx`) on `<state>/lock`.
- **Re-checking.** While applying, Desktop's state is re-checked every 250 ms, in case it launches
  or switches accounts mid-run.

## The background agent

`cc-same install` (or the app's switch) copies the binary to `<state>/bin` and registers it to run
`watch` at login: a LaunchAgent on macOS, a `Run` value on Windows (a windowless build, so nothing
flashes), and a systemd user service on Linux, with an XDG autostart fallback. The Mac app is the
exception: it registers its own executable where it is, because the app's signature covers that
file only inside `CC Same.app`, and macOS refuses to run a copy of it anywhere else (0.1.0 and
0.1.1 made that copy; the app sets such an agent up again when it opens). For the same reason it
won't set the agent up while it runs from a disk image. The agent:

- polls a cheap fingerprint of the index folders and Desktop's `config.json` every 2 seconds;
- waits up to 6 seconds for a burst of writes to settle, then syncs;
- runs a full pass every minute anyway;
- writes a heartbeat to `<state>/agent.json` every 15 seconds, which the app reads.

On macOS the LaunchAgent names the app it belongs to (`AssociatedBundleIdentifiers`), so System
Settings lists it as CC Same rather than under the name on the signing certificate.

It needs no network access. A full pass over three accounts with about 200 sessions each peaks at
roughly 25 MB of memory.

`<state>` is `~/Library/Application Support/cc-same` (macOS), `%APPDATA%\cc-same` (Windows)
or `~/.local/share/cc-same` (Linux).

## The desktop app

The app is a window over the same engine, plus a menu bar (macOS) or notification area (Windows,
Linux) icon. The icon keeps running when the window is closed and shows the headline, *Sync now*
and the background switch; it is a `tray-icon` status item on macOS and Windows and a
StatusNotifierItem (`ksni`) on Linux. With the icon hidden, closing the window quits the app.
*Open at login* registers the app to start with `--hidden`, so it comes up in the tray only.
On macOS the app is an `LSUIElement`: it takes the regular activation policy (a Dock icon, a
place in ⌘-Tab) while its window is open and goes back to accessory when the window closes,
unless *Always show in the Dock* keeps it regular.

The app never syncs by itself: it reads, and runs the engine when you press *Sync now*. The
background switch installs the same agent as `cc-same install`.

Its preferences live next to the sync settings in `<state>/config.json`: `appearance`
(`system`, `light`, `dark`), `language` (`system` or a code such as `zh-CN`), `tray`, `dock`
(macOS), `checkUpdates` and `autoUpdate`.

### Updates

The app is the only part that goes online, and only for this. A few seconds after it starts and
then once a day it asks GitHub's API for the latest release. When there is a newer one:

1. It downloads the archive for this system (`CC-Same-<version>-<platform>`) into
   `<state>/updates` and checks its size and SHA-256 against the digest GitHub recorded at upload.
2. It unpacks the archive and starts the new program with `--version`, which must answer with
   the expected version. On macOS the new bundle must also pass `codesign --verify --deep --strict`
   and be signed by the same team as the running copy (a copy without a team, built locally,
   accepts only what Gatekeeper accepts).
3. It swaps the new copy in: on macOS by renaming the bundle, on Windows by renaming the running
   program aside (Windows allows that, not overwriting it), on Linux by replacing
   `bin/cc-same-app`, and `bin/cc-same` next to it. Without permission to write there, it offers
   the download page instead.
4. It starts the new copy with `--after-update <pid>` and quits; the new copy waits for the old
   one to exit, then removes what is left of it.

With *Install updates automatically* on (the default), step 3 waits until the window is closed or
the app quits; otherwise **Update** does it all at once. A development build does not update
itself. The background agent keeps running the version it started with, so after an update the
app sets it up again the next time it starts. *What's new* shows the
release notes, from [CHANGELOG.md](../CHANGELOG.md).

## Transcripts

CC Same copies session records, not transcripts: every account already reads the same
`~/.claude/projects`. Since Claude Code 2.1.248 the transcript of a session started or last
continued in Claude Desktop or Cowork is kept at any age. `desktopSessionCleanupPeriodDays` can give
those an age limit, and a managed `cleanupPeriodDays` applies to them too. `cleanupPeriodDays`
(30 days by default) still covers terminal sessions and other data, and before 2.1.248 it covered
Desktop sessions as well. A session whose transcript is gone still shows in the list but opens empty.

CC Same warns only when Desktop sessions would lose their transcripts within a year.
**Keep them** in the app, or `cc-same retention --keep`, removes the Desktop limit (on an older
Claude Code it raises `cleanupPeriodDays` to ten years instead), backs up the settings file first,
and can be undone with **Undo** or `cc-same retention --undo`. Don't set `cleanupPeriodDays` to
`0`: Claude Code rejects it.

## Switching accounts

Claude Desktop keeps one sign-in: the claude.ai web session (the `Cookies` database and the
`Local Storage`, `Session Storage`, `IndexedDB` and `WebStorage` folders) and the tokens it caches
in `config.json` (`oauth:tokenCache`, `oauth:tokenCacheV2`, `lastKnownAccountUuid`), all encrypted
with a key in the login keychain. Signing out ends that sign-in on the server, so switching by
signing out and in again loses it.

CC Same switches without signing out (macOS for now):

1. It asks Claude to quit, the way the Dock does (SIGTERM, so no "control Claude" permission is
   needed), waits for it and its helpers to exit and for its updater to finish, and takes the
   sync lock. The other programs in Claude's app don't count: its crash reporter, for one, can
   keep running after Claude quits. With work in progress, Claude asks first ("Claude is still
   working"); CC Same reads the answer from Claude's `main.log`
   (`vetoed by before-quit interceptor`, then `[updater-guard] restart deferred` for Wait for
   Claude). While Claude asks, CC Same says so and can stop waiting (Cancel in Claude leaves no
   trace to read; after ten minutes it gives up anyway); when the answer is to wait, it waits as
   long as the work takes. Stopping changes nothing.
2. It moves Claude's sign-in, as it is, to `<state>/logins/<account>` (a rename on the same disk;
   the account is `lastKnownAccountUuid`), and moves the target account's back in its place: the
   files as they were, and the `config.json` keys written back in Claude's own format.
   `bridge-state.json`, tied to the old account, is dropped; Claude makes it again.
3. It starts Claude again if it was running. So does a switch that fails after Claude quit, with
   nothing changed. A switch from the window or the menu bar opens Claude even when it was closed;
   `cc-same switch` leaves a closed Claude closed.

Nothing is decrypted, read, refreshed or sent anywhere: Claude's own files move between two
folders on the same Mac. Tokens rotate while Claude runs, so the sign-in being left is saved afresh
at every switch, and a saved copy is put back only once. Every move is written to a journal first:
a failed switch is undone, and one cut short (a crash) is undone or finished the next time.

To add an account, CC Same sets the current sign-in aside and restarts Claude on its sign-in page;
signing in there goes through Anthropic's own flow as usual, and CC Same takes note once Claude has
a new sign-in. A sign-in left unused for about four weeks expires on the server; Claude then asks
to sign in again, and nothing else is lost.

Why not trade only the token, as [claude-swap](https://github.com/realiti4/claude-swap) does for
the Claude Code command line? Desktop does not use that login at all: it hands its Code and Cowork
sessions its own token (`CLAUDE_CODE_OAUTH_TOKEN`), and keeps its sign-in in a running web session
that a restart is the only way to change. Trading Desktop's tokens would also mean decrypting and
handling them, which CC Same never does. It keeps the files whole and unread instead, and moves
rather than copies them, so a sign-in whose tokens rotate is never put back twice. The Claude Code
command line has a sign-in of its own, which CC Same leaves alone; one `CLAUDE_CONFIG_DIR` per
account is Anthropic's way to keep several there.

### The list of accounts

The accounts to switch between are a numbered list in `<state>/accounts.json`, the way claude-swap
keeps one. An account joins by itself the first time CC Same sees Claude signed in to it (the app,
the background agent and the command line all look), or when a sign-in is kept for it, and keeps
its number until it is removed. Accounts that only have session folders, signed in to before CC
Same kept sign-ins, are shown apart until Claude signs in to them once more.

- **Next Account** (the menu bar, or `cc-same switch` without an account) goes to the next number
  after the account in use that has a sign-in kept, starting over after the last.
  `--strategy next-available` skips accounts whose plan was used up when Claude last read it, and
  `--strategy best` picks the one with the most left.
- An **alias** (`cc-same alias 2 work`, or the pencil beside an account's name in the window) is a
  lowercase name of up to 24 letters of any script, digits, `-`, `_` and `.`, not only digits. The
  window shows it in place of the email (or of the ID, when CC Same doesn't know the email).
  Anywhere an account is named, its number, alias, email or the start of its ID works.
- An account can **sit out** of Next Account (`cc-same disable`, or the check mark in its row's
  menu) and still be switched to by name, or **move** to another number (`cc-same move`), trading
  places with the account that had it.
- **Removing** an account (`cc-same remove`, or its row's menu) forgets the sign-in kept for it. Its
  sessions stay; the account Claude is signed in to cannot be removed, since it would join again at
  once.

### Plan usage

While it runs, Desktop asks claude.ai how much of the open organization's plan is used, and keeps
the answers for 30 days in `plan-usage-history.json` (`fh` is the 5-hour window and `sd` the
weekly one, in percent). It asks when it starts, when the account changes, when its menu bar menu
opens (a right-click on its icon), and every 15 minutes in between. Since October 2026 (Desktop
2.19675) a switch on Anthropic's side can pause those in-between checks until the menu has been
opened in the last 24 hours: `main.log` then says `[plan-usage] background poll paused: tray not
opened recently`, and even the open account's numbers stand still until Claude restarts, switches
accounts or its menu opens.

CC Same shows the newest answer for each account. It never asks Anthropic itself, so an account's
numbers are as fresh as the last time Claude asked: a reading older than half an hour shows its
age (for the account Claude is signed in to, with how to have Claude check again), a 5-hour
reading older than five hours counts as a window that has started over (or as unknown for the
account Claude is signed in to, which may be filling a new one), and a weekly one older than a
week is not shown.

The samples name an organization, not an account. Desktop only gets an answer for an organization
the signed-in account belongs to, so the samples taken after an account loads (the time of its
`Initialization succeeded` line in `main.log`) belong to its organizations, and CC Same notes them
in the list. Other samples are attributed by organization: one used by a single account belongs to
it (from what was noted, else from the session folders). An organization several accounts share,
such as a team, is left out rather than guessed.

## Sidebar groups

*Opt-in (`cc-same config --groups on`). A Rust port of the group merge in
[claude-desktop-session-sync](https://github.com/RasmusKD/claude-desktop-session-sync) (MIT,
RasmusKD; its license is in `LICENSES/`); the code is `crates/core/src/groups.rs`. The lock and the
restore were hardened in review by mosleyit.*

Custom sidebar groups (a name, the chats in it, their order) are stored per account and
organization in Claude's **Local Storage**, a LevelDB under `Local Storage/leveldb` in Claude's
data folder, in two keys of the `https://claude.ai` origin: `dframe-store` (what the sidebar
loads) and `LSS-persisted.dframe-group-scopes` (a pruned copy). Chromium stores strings as a
format byte plus Latin-1 or UTF-16LE, and keeps a `META:` record with the origin's size and
modification time, which has to be kept right when a value changes. Claude also mirrors the value
into `claude_desktop_config.json`.

A run, only when Claude is closed:

1. Copy the database twice: one pristine backup, and one to read from. (Opening a LevelDB changes
   its files, so nothing is opened in place until a write is certain.)
2. Read each included account's entry and merge them **three ways** against the result of the last
   run (`groups/groups-base.json` in the state folder). A group no base knew is an addition; a
   rename or reorder in any one account wins over the base; a chat follows the account that moved
   it.
3. A group counts as **deleted** only when an account lacks it *after that account was last seen
   in step with its server copy* — otherwise an account that simply had not received the group yet
   would delete it everywhere. A deleted id is remembered and never returns, even if an account
   that missed the deletion hands it back later. With no base, nothing is deleted.
4. The server copy is the truth for each account: at start Claude replaces the local list with it,
   unless a **pending marker** (`ccd-sync-pending:ccd/dframe-store`) names the account it starts
   on, in which case it pushes the local list instead. So the merge sets that marker for the
   account Claude will start on; the other accounts pick the merged groups up when you switch to
   them. Start Claude on your usual account after a merge.
5. Write both keys and the `META` record in one batch, reopen the database and check the values
   read back; if anything is wrong, put the backup back. Keep the last five backups.
   - The backup is made first and verified (the same files at the same sizes, and a `CURRENT` that
     names a manifest that is there). Then the run takes the database's lock and keeps it until it
     is done, the restore included: the kind of lock Chromium takes (`LockFileEx` on Windows; on
     Linux and macOS an `fcntl` write lock, plus a `flock` against another run of this program). A
     Claude that is running holds it, so the run stops without opening the database: it was not
     touched, so nothing is put back and the copy is thrown away (it would only push real backups
     out of the five). Claude is asked about once more after the lock is taken (a `claude.exe`
     that cannot be inspected counts as running, with its own message: your session, another
     user's, or unknown).
   - An `fcntl` lock is lost as soon as the process closes any handle to the file, and the LevelDB
     crate opens and closes `LOCK` itself, so the database is opened with an environment that is
     the crate's own except that it leaves locking to the hold (`dblock.rs`). Opening uses no info
     log, so Claude's `LOG` is never renamed or truncated.
   - Because the lock is held throughout, a failed open, write or read-back is always undone from
     the backup. The restore is two steps so that it is finished or not started: the backup's
     files are copied in beside the database and a note naming them is written; the files are
     then renamed into place with `CURRENT` (which names the manifest) last, logs the backup lacks
     are removed before that rename, and the note is deleted. A note left by a crash is finished by
     the next run before it reads the database. A backup without `CURRENT` is refused, and a note
     is only believed if it names plain file names in the database folder.
   - If even that restore fails, the copy from before the run is kept as
     `groups/leveldb-unrestored-<time>` (the last ten; the rotation of ordinary backups never
     removes them) and the error names it. A run that was cut short leaves its copies behind: the
     next run (not a dry run) removes the read copy and keeps the backup as
     `leveldb-backup-<time>-interrupted`. `groups --backups` lists every kept copy and
     `groups --restore NAME` puts one back (Claude closed): it keeps what is there, takes the same
     locks, and sets the record of the last merge aside, as an older database would make the next
     merge see deletions that never happened.
6. Splice the merged value into the config file's mirror key as raw text (a walk from the document
   root, so a look-alike key elsewhere is never touched; every other byte, including a byte order
   mark, stays), after copying the file.

What it does not do: it never runs while Claude does (on Windows, Claude keeps running in the tray
when its window is closed, so quit it from the tray first), and it has been tested against
databases built to the same layout, not against a real Claude profile. If a future Claude changes
the layout, the run finds no group keys, or JSON it cannot read, and changes nothing.

## What cannot be synced from the outside

- **Sidebar groups and order, while Claude runs.** Desktop keeps them per account and organization
  in its web storage (`dframe-store`) and syncs them with the server as the user setting
  `ccd/dframe-store`. At every start and account switch the server's copy replaces the local one,
  and the storage is a database Claude holds open. They can only be merged while Claude is closed
  (see [Sidebar groups](#sidebar-groups)), and reach an account's server copy only once Claude has
  started on it.
- **Pins.** They are star-synced with each account's server settings, so they stay per account.
- **claude.ai chats, projects, memory, cloud Code and Cowork sessions, connectors, routines.**
  These live in each account on Anthropic's servers.
- **Cowork tasks.** Since October 6, 2026, new Cowork tasks on Pro and Max plans run in the cloud,
  so they belong to the list above. CC Same leaves local ones (`local-agent-mode-sessions/`) alone
  as well; it only reads their records to learn each account's email address.

## Desktop's own importer

Desktop 2.9939 has **Import Claude Code CLI Sessions…** in its menu. It finds sessions from other
organizations too. It is a one-off copy, though: archive state and permission grants are not
restored, and later changes do not follow. CC Same keeps every account identical continuously,
so the importer finds nothing left to import.
