# SkyrimModSync: design

`sms` shares a Skyrim mod setup between friends. A mod list resolves into a pack (every file, pinned by hash, with
where its bytes come from); players sync it, enable it in their game, play, and disable it.

Decisions (2026-11-25):

- **Files, not recipes.** What players receive is the per-file pack. No Wabbajack-style patching or rebuilding:
  anything that isn't a plain archive member comes from the host.
- **Our own mod list.** A JSON list with one source per mod (nexus, url, github, local) and a simple install rule
  (`folder`, `root`). Mod organizer setups (MO2, Vortex, Wabbajack) become converters into it later; the pack is the
  stable interface.
- **A pack code is a secret gist's id** (v0.7). `sms host` uploads the pack there itself (the GitHub CLI's login, or
  a token asked once). A pack with no host-only files needs no host online. Short codes would need a lookup service
  we run; not worth it while codes are copy-pasted.
- **No mod manager for players.** Enable / disable deploy the pack into the game folder, Vortex-style, journaled;
  players start Skyrim from Steam (SKSE's loader sits in Steam's launcher slot). A host whose game is
  downgraded (Skyrim Runtime Swapper, 1.7.104 to 1.6.1170) shares the downgraded game files themselves: the
  host sends every licensed file a friend's differs in, SkyrimSE.exe and the .esm files too (2026-11-29; before,
  only BSAs and Creation Club files, and a swapper pack left the launcher slot alone). The swapper stays out of
  the pack, so Steam's Play starts SKSE as for any pack. Steam's and Bink's DLLs never travel.
- **Double-click for players** (v0.7): `sms` in the Skyrim folder, run with no command, asks the mods folder, the
  Nexus key and the pack code once; later runs take the last code with Enter. One command for hosts: `sms host`.
- **Nexus only through the user's own API key** (Premium downloads; `sms setup` asks; without Premium the host saves
  archives by hand into `downloads/`, and players get the files from the host).
- **A simple window for players** (v0.8, egui): double-clicking opens it on Windows (the console it
  started with is closed), `sms gui` anywhere; a Setup section (folders, Nexus key), pack code, Check (the
  out-of-sync list), Download and enable, Disable, Cancel while busy. It shows the same lines the terminal
  prints (each step, download progress with speed and time left, the result), one for one. Hosts and
  scripts use the CLI, `--json` everywhere. Linux and Windows releases.
- **Linux players get an AppImage** (v0.12, 2026-12-03): `sms-linux-x86_64.AppImage`, one file to
  double-click like the Windows .exe. AppRun is sms itself (no bundled libraries: X11, Wayland,
  xkbcommon and GL are loaded at run time, as the plain binary always did, so it links only glibc);
  built from the release binary with mksquashfs and AppImage's own runtime, pinned by hash. With no
  command and no terminal on stdin the window opens when there is a desktop (`DISPLAY` or
  `WAYLAND_DISPLAY`); otherwise the CLI runs as before (ssh, cron, pipes). X11 (XWayland on a Wayland
  desktop) is preferred, the window tested there; native Wayland only without it. The program's own
  file is `$APPIMAGE`, not the binary in the read-only mount: the game folder beside it, the default
  mod list beside it, the update's target and the relaunch after it. `$APPIMAGE` counts only when the
  running binary is inside `$APPDIR`: an AppImage terminal (Ghostty) passes both on to every shell,
  and a plain sms run there would otherwise update over the terminal. The plain binary stays in the
  release for terminals and for its own updates. Started with `--appimage-extract-and-run` (no FUSE),
  the runtime strips the flag and sets nothing; its `APPDIR` is `appimage_extracted_<hash>`, so the
  relaunch after an update sets `APPIMAGE_EXTRACT_AND_RUN=1` then. The runtime's license (MIT, naming
  the libraries linked into it) ships inside, at `usr/share/doc/appimage-runtime/LICENSE`.
- **General**: codes and links travel between friends; no catalogue, no mod content shipped.
- **RAR read in-process** (the `unrar` crate, RARLAB's unRAR source): Nexus mods shipped as .rar work like
  zip/7z for everyone. unRAR's license allows extraction only and is not GPL-compatible as such; accepted
  (2026-11-26) over host-only conversion with an external tool. Members over 256 MB unpack to a temp file.
- **Reports gated on both sides** (v0.10): friends see and confirm what they send; the host accepts each
  offer at its terminal. Anyone with the pack code may offer; only a yes writes anything.
- **Self-update** (v0.10): the newest GitHub release, checked at every start (v0.10.1; once a day before); asked first; the binary is
  checked against the release's SHA256SUMS and swapped in place (Windows: the old one renamed aside; an
  AppImage replaces its AppImage file with the release's AppImage, the running copy keeps its mount).
  The command then runs again in the new sms and never goes on in the old process (v0.12.1); the
  relaunch path is taken before the swap, since Linux then names the running program "<path>
  (deleted)". Before, the re-run failed there and the old code went on, misreading files newer
  versions wrote (0.10.6 read a v0.11 journal.json as its bare list). The window, if the new sms does
  not start, stays busy and asks to be restarted. JSON read errors name the file by folder and name.
- **The player's settings outlive the pack** (v0.11, for a 175,000-file pack kept on for months): config
  files the pack placed follow dpkg's conffile rule; `Data/` files the game makes while the pack is on
  stay, and leave and come back with it; the same pack enabled again while on is updated in place.
- **Simple and fast** (v0.5): one hash (BLAKE3, parallel), no signing layer (iroh authenticates the host), the host
  serves files from where they are.

## The whole flow

```
host:    sms host [modlist.json]
         → unload own pack → publish (resolve, pin) → pack.json to the host's secret gist
         → enable here → serve files until Ctrl-C (needed for players without Premium, local files)
pack  = files {path, size, blake3, from} + plugins + loadorder + ini + host id
        from = base (player's own copy must match) | archive{hash, member} | host

players: sms (no command; setup on the first run) → pack code (gist id or link)
         → fetch pack → list what is out of sync, ask → sync, enable → Play in Steam → sms disable
         (`sms check` lists only; `--yes` skips the question; the host's own sync never asks)
the list: files and bytes in all, per mod (count, size, where from, every path), game files from the
  host (missing / different, the host's hash and the player's), the player's own game files kept though they
  differ; `--files` prints each path. The window draws it as a tree instead (mods with their paths, only
  the rows in view drawn; game files by rules::game_group) where a differing game file can be unticked:
  enable saves those to keep_yours. Its log has no per-path lines, so a 175,000-file pack stays light
```

## 1. The mod list (`list.rs`)

```
mod = name + one source: nexus{mod, file} | url | github{repo, asset?} | local (folder or archive; * = newest)
      + folder (only that folder inside the archive) + root (files beside SkyrimSE.exe)
install rule: root files → game root; Data/… → Data/; a mod with a Data/ folder installs
only that and its root files (SKSE: skips src/); otherwise everything → Data/; fomod/ never
later mods win conflicts; plugins = load order; ini = shared settings
sms host add SOURCE [--list] (Nexus file link | local folder/archive): appends, or replaces the same
  mod; its Data/*.esp|esm|esl join plugins. sms host remove NAME|LINK|PATH: takes the mod and its plugins out
```

## 2. Publish (`host.rs`)

```
every archive first: cached by source; Nexus link (Premium) or downloads/<name> by hand
  (missing ones listed together with their Nexus links); github → newest release asset
base files: the host's own licensed game files (version/edition check for players); the host serves its
  base BSAs and cc*.esm/esl / _ResourcePack.esl / Skyrim.ccc to players whose copy is missing or differs
members listed once per archive hash; each mod's files by its install rule
published.json = pack + local files + archive members (the host serves either,
extracting a member on first request); --output writes pack.json
```

Converting a Vortex install (`vortex.rs`, 2026-11-29): `sms host vortex --game --downloads [--collection …]
[--ini-before] [--host-files] [--output]` writes published.json; `sms host --published` serves it. Vortex ran
the installers, rules and load order; sms replays none of it, it only finds each finished file's bytes:

```
archives: every member BLAKE3'd once (streamed; solid 7z one pass; biggest first, --threads at a time)
  work/archives/<name>.json, valid while the archive's size and mtime are; + archive BLAKE3 and MD5
ids: collection.json source.md5 → nexus{mod, file} (direct → url); an archive without ids → its files
  from the host (members served from it), listed
game folder walked once, hashed once (work/hashes.json):
  Vortex markers / manifests, rules::ignored, rules::stays, executables → skipped (reason → folder → count)
  rules::protected → base (the existing rules; also when a mod deployed over it: listed)
  --host-files path or pattern (* ?) → host
  else by hash: candidates = members with these bytes; pick: has ids > the Vortex mod's own archive
    (the one holding most of that mod folder's files, its name breaking ties) > member at the same path
    > smaller archive
  no member: in Vortex's manifests → review (the archive's version shipped when the mod's own archive
    has exactly one member at that path; else not shipped); not in them → skipped
plugins = Plugins.txt lines, loadorder = loadorder.txt; ini = keys that differ from --ini-before minus the
  player's (SkyrimPrefs Display/Controls/Launcher, Audio, Bethesda.net, CreationsMenu, store flags)
Runtime Swapper: the pack needs the downgraded game files, which are in the game only while Skyrim runs
  (or after the swapper's persistent downgrade). The converter checks each against the swapper's manifest
  (SHA-256), copies it to host/runtime/ (what the pack names and the host sends; a copy from an earlier run
  serves once the game is restored) and refuses (runtime_not_downgraded) when one is neither. The swapper's
  own files (its exe, version.dll, RuntimeSwap/) are left out. While the game is as Steam installed it, each
  downgraded file also gets a patch from the installed one (zstd with the installed file as its prefix,
  kept in host/patches/, reused while Skyrim runs): pack.patches names {file, base, hash, size}
```

Measured 2026-11-29 (Gate to Sovngarde + 2 add-ons, 188,834 files / 128 GB, 2,208 archives / 66 GB, SSD, 28
cores): cold run 9 m 47 s (archives 337 s at 200 MB/s with 10 threads, game hashing 239 s, matching 7 s),
peak 7.0 GB RSS; warm run 11-18 s, 0.47 GB. 175,408 files (175,212 matched, 177 base, 1 host), 2,094
archives, pack.json 92 MB, published.json 115 MB. The host's own sync of it (members out of the archives, 6
at a time) 497 s for 102 GB; enable 3.3 s, plan 1.3 s, journal 55 MB, 188,590 ops; every pack path then held
the pack's bytes, identical to Vortex's except the 18 files the review names.

## 3. Transfer (`peer.rs`)

```
one iroh connection, one stream per request, 8 at a time:
  "pack"                  → the pack JSON
  "pack.gz"               → the same, gzipped
  "file <hash> <offset>"  → '1' + bytes from the host's own file, or '0'
  "zfile <hash> <offset>" → '1' + compressed size (8 bytes LE) + zstd bytes from the offset; '2' where
                            compressing saves under a tenth (the friend asks for "file" then)
friend writes <hash>.part (.zpart compressed), checks size and hash, renames into the store; a cut file
resumes; small files go first. A hash may be a pack file's, a patch's, or a pack archive's.

What a friend asks the host for (sync.rs), in this order:
  1. archives Nexus or a link failed to give after 3 tries: whole, where the archive is not much larger
     than the files wanted from it (else those files one by one, each extracted by the host)
  2. patches for game files whose own copy is the patch's base; applied locally, checked by hash
  3. every file still missing, compressed where the host offers

Route: iroh starts each connection on a relay and moves to a direct path when the routers allow. Measured
2026-11-29 through the public relay only: 0.13 MB/s, 6.5 s round trips; direct on one machine 276 MB/s.
Both sides say which route they have; `sms host --port N` binds a fixed UDP port to forward on the router
(keeping the relay for finding each other). SMS_RELAY_ONLY=1 makes a friend use the relay only (tests).
```

Reports (`reports.rs`, v0.10), the other way, both sides asked:

```
friend: Send reports / sms send → the list's patterns, last week, newest 10 → hashed offer → asked
  "offer\n" + JSON{from, files[name,size,hash]}  → host asks at its terminal (one at a time; 5 min,
                                                     Ctrl-C or no terminal = no)
  ← '0' | '1' + offsets (bytes the host has: resume; size = has it)
  "put <i> <offset>\n" + bytes (only on the accepted connection) → received/<from>/<name>, hash-checked
```

## 4. Sync (`sync.rs`)

```
plan → what the game and store lack; licensed files rules::host_sends (SkyrimSE.exe, the .esm files, the game
       BSAs, cc*.esm/esl/bsa, _ResourcePack.esl/bsa, Skyrim.ccc) missing or different → from the host (placed over the
       player's, restored on disable), except the ones that differ and settings keep_yours names (paths or `*`
       patterns): the player's stay (journaled Same, check "yours"); steam_api64.dll / bink2w64.dll that differ → refuse (version/edition); the voice BSA is never in the pack
       and stays the player's (their language; every other game BSA holds all languages)
archives 3 at a time: Nexus link (key) or URL → hash checked → wanted members into the store
any failure / no key → those files from the host
```

## 5. Enable / disable (`deploy.rs`)

```
one walk of the game folder (folded path → real casing)
plan: Dir, Aside (friend's Data/ files not in the pack), Place (hardlink; config copied;
      SKSE's loader in SkyrimSELauncher.exe), User (Plugins.txt, loadorder.txt, INIs merged)
      Same (the game has the pack's file already: the friend's), Keep (kept files back, below)
journal.json {pack, ops} written once → carried out → `loaded` marker (v0.10 journals: a bare op list,
      read as is; a place's hash comes from its source, a store object's name)
disable: kept first (below), then the journal backwards, each step tolerant of one that never ran;
      interrupted = undone first; .skyrim-mod-sync/ goes except kept/
the hash cache learns what a load linked in (path, size, mtime), so an update reads none of it again
```

What the player and the game made (v0.11), kept under `.skyrim-mod-sync/kept/<blake3(pack name)>/`:

```
config (COPY extensions): sms placed P (Place.hash), disk D, new pack N
  D = P (or any hash sms placed there)          → N
  D ≠ P, N = P                                  → D stays
  D ≠ P, N ≠ P, D ≠ N                           → D stays, N beside it as <name>.sms-new, reported
                                                  (kept_yours) once; P := N
  other files always N
game-made: at first enable every Data/ file the pack doesn't name is the friend's → Aside. With the pack
  on, Data/ files nobody placed or set aside can only be the game's (or the player's while playing):
  disable moves them, and changed configs, to kept/ (a set-aside path only once its own file is in
  the backup, so a cut-short enable keeps nothing of the friend's); empty folders they leave go
journals from v0.10 (a bare op list) name no Same file: unload sweeps nothing from Data/ for them, and
  an update makes the pack paths they don't name Same, and backs up (original) a Data/ file it replaces
  that they don't name (configs: the three-way rule). The journal keeps `legacy` through updates until the
  pack comes out, so a file of the player's the new version drops is never swept either. Licensed files (rules::protected) are never the
  game's: never swept, never adopted (v0.11.0-0.11.3 swept a v0.10 friend's own BSAs and .esm files
  into kept/, and the next enable asked the host for ~12 GB of them, 2026-12-02); a pack file kept/ holds
  with the pack's hash comes back (Keep, journaled Same) instead of downloading; one in another version
  comes back too (Keep) and is then the original the pack's goes over (Place original: restored on disable)
enable of the same pack: kept game files → Keep; kept configs → the rule above with P from kept.json;
  a kept file the pack now ships: config → conflict, other → the pack's; kept/ removed once loaded
update in place (enable, same pack name, loaded): plan = only differences, steps
  Remove (dropped; a changed config in Data/ stays as the game's), Restore / Backup (the friend's
  own root file back / out of the way), Dir, Place (changed, new), User (only if the text changed)
  journal = old ops + new ops, `loaded` removed → steps → journal = the new compacted ops, `loaded`
  a crash = an interrupted load: the next command undoes all of it (kept as above), then a full enable
```

Measured on v0.5 (this machine, 22 GB clean game, page cache smaller than the data): a cold publish read 10-17 s
(v0.4.1: 21 s); memory-mapped hashing was slower (25-32 s) and was dropped. Binary 9.5 MB (v0.4.1: 26 MB), same
speed (size-optimized build, hashing/unpacking/crypto at full optimization).

### The player chooses which differing game files sync (2026-12-03)

Several friends were asked for ~12 GB, about all of `Skyrim - *.bsa`, and the cause is not proven (a
v0.10 → v0.11 kept/ sweep, or BSAs that differ from the host's byte for byte). Everything that differs still
syncs by default (the safe choice: same game everywhere), but the player decides: the check's tree in the
window has a checkbox per differing game file and per kind, and `sms setup --keep-yours` / `--sync-yours`
does the same from the command line. Kept files are journaled Same, so enable and disable leave them alone.
Missing game files and mods have no checkbox: the pack does not load without them. The textures, meshes and
sounds BSAs (11.35 GB of a 1.6 game) only look and sound different; the exe, .esm files, Interface and
Shaders follow the game build, so keeping those is the player's risk. Ticking a kept file again while the
pack is on updates in place (theirs go to the backup); unticking one the host's copy is already on keeps
the host's until disable.

## Later

Converters into the mod list or straight into a pack (scanning an installed game folder against the downloaded
archives, MO2, Vortex, Wabbajack), macOS (CrossOver), hosting from the window, peers sharing
files they already have.

## Not yet tested

Playing a converted pack, a friend syncing one from Nexus or `sms host --published` serving it, Windows gameplay, Steam's Play starting SKSE through the launcher slot, a real Nexus Premium download, the window
on Windows (double-click detection, closing the console), keep/update in place (v0.11) on a real large pack
or on Windows (tested on fake games on Linux only). Tested in v0.7: the double-click flow on a fake game, P2P
through iroh's public relays (same machine), the real gist upload; in v0.8 the window on Linux (X11, fake game:
check, enable, disable). Tested in v0.12: the AppImage under Xvfb with no terminal (the window opens,
the game folder found beside the AppImage), its CLI, its update swap on a temp file; not tested: native
Wayland (no headless compositor here; the backend choice is unit-tested), a real update of an AppImage from a
release, file managers that start programs with a terminal on stdin.
