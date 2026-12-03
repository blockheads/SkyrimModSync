# SkyrimModSync

Play Skyrim with your friends' exact mod setup. The host shares a pack code; friends paste it, play, and
turn it off afterwards to get their own game back.

## Play

1. Download `sms` from the [latest release](https://github.com/blockheads/SkyrimModSync/releases/latest)
   (Windows: `sms-windows-x86_64.exe`; Linux: `sms-linux-x86_64.AppImage`) and put it in your Skyrim
   folder (the one with `SkyrimSE.exe`; on Linux, Steam's `steamapps/common/Skyrim Special Edition`).
   On Linux, mark it executable once: right-click → Properties → "Allow executing as program", or
   `chmod +x sms-linux-x86_64.AppImage`.
2. Double-click it: a window opens. Under **Setup**, check the folders and add your Nexus API key if you
   have one. Paste the pack code your host gave you and press **Check**.
3. It lists what your game lacks (how many files and how big, per mod; game files from the host, saying
   which of yours differ; your own mods it sets aside while the pack is on). A tree shows the same by kind
   (mods, each with its files; game BSAs, plugins, Creation Club, the exe): untick a game file you already
   have (one that differs from the host's) to keep yours and skip its download.
   The download size follows. **Download and enable** gets it and turns the pack on, saying each step as it goes
   (downloads show their speed and time left; **Cancel** stops, keeping what finished).
4. Start Skyrim from Steam (SKSE starts with it). If the host's game is another version than yours (a
   downgraded one, say), enable puts the host's game files in and disable puts yours back.

**Send reports** sends your host the files their list names (a mod's exported logs or crash reports
from the last week): the first press lists them, the second sends them, and your host accepts first
(`sms send`, or `sms send FILE...` for files you choose).

When you're done, **Disable** (or `sms disable`) puts your game back as it was. Open it again and press
Check to get the host's newest pack.

From a terminal, `sms` asks the same questions as text and prints the same lines as the window: it lists
what is out of sync and asks before downloading (`sms enable <code>`; `--yes` skips the question). `sms gui` opens the window on any system.

On Linux the AppImage is the same program: `./sms-linux-x86_64.AppImage check` runs a command, and with
no command it opens the window when started from the desktop (no terminal; X11 or Wayland). It needs
FUSE, as every AppImage does; without it, run it with `--appimage-extract-and-run`. The plain
`sms-linux-x86_64` binary is the same without the AppImage wrapper, for terminals and servers.

A Premium Nexus key downloads Nexus mods from Nexus; without one, mods come from the host, who must have
`sms host` running while you sync.

## Host

Write a mod list, `modlist.json`:

```json
{
  "name": "Our pack",
  "mods": [
    { "name": "SKSE", "nexus": { "mod": 30379, "file": 795992 },
      "folder": "skse64_2_03_01", "root": ["skse64_loader.exe", "skse64_1_7_104.dll"] },
    { "name": "USSEP", "nexus": { "mod": 266, "file": 800977 } },
    { "name": "Our mod", "github": { "repo": "OWNER/REPO" } },
    { "name": "Tweaks", "local": "tweaks" }
  ],
  "plugins": ["unofficial skyrim special edition patch.esp"]
}
```

Each mod comes from `nexus`, `url`, `github` (newest release) or `local`: a folder or archive, next to the
list or absolute, sent by the host over P2P. A `*` in a local name picks the newest match, so
`"local": "/path/to/build/package/MyMod-*.zip"` shares your latest build with no release. Its
files go into `Data/`; `folder` picks a folder inside the archive, `root` lists files that go next to
`SkyrimSE.exe`. Later mods win conflicts. Archives can be zip, 7z or rar.

To change the list without editing it (the list in this folder, or `--list FILE`):

```sh
sms host add "https://www.nexusmods.com/skyrimspecialedition/mods/266?tab=files&file_id=800977"
sms host add ~/mods/MyMod.zip        # or a folder; the host sends its files
sms host remove "unofficial"         # by name (or part of it), Nexus link or path
```

`add` puts the mod's plugins at the end of `plugins` (the same mod again replaces its entry, for a new
version); `remove` takes them out. Run `sms host` again to share the change.

Then, in the list's folder:

```sh
sms host
```

It builds the pack, uploads it to a secret gist (using your `gh` login, or asking once for a GitHub token
with the gist scope), turns the pack on in your own game, prints the pack code and sends friends the files
Nexus can't, until Ctrl-C. The code stays the same when you change the list and run it again.

Without Nexus Premium, `sms host` lists the archives to save by hand into `downloads/` next to the list.

While a friend gets files from you, `sms host` shows how much, how fast and by which route. Where the two
routers will not connect directly the files go through a public relay server, which is far slower (around
0.1 MB/s). To avoid that, run `sms host --port 47123` (any free UDP port) and forward that UDP port to
your computer on your router.

A setup Vortex already installed (a Nexus collection, say) converts without a list: each file in the game
folder is matched by content to a member of the archives Vortex downloaded.

```sh
sms host vortex --game "<Skyrim folder>" --downloads "<Vortex downloads>/skyrimse" \
  --collection collection.json --ini-before "<INIs from before the mods>" \
  --host-files my-files.txt --output pack.json
sms host --published        # share it as `sms host` does
```

It prints what it matched, what it skipped (by folder) and the files to review: deployed files that differ
from every archive member (the pack names the archive's version) and archives it couldn't read or that have
no Nexus ids. Files you list in `--host-files` (paths or `*` patterns) are sent by you.

To get friends' reports, name them in the list (`Documents/` is the game's Documents/My Games/Skyrim
Special Edition, `Game/` the Skyrim folder; `*` in the file name):

```json
"reports": ["Documents/SkyrimCoop/SkyrimCoop-*.zip"]
```

When a friend sends some, `sms host` shows who and what and asks; a yes puts them in `received/<friend>/`
next to the list. Nothing arrives without your yes.

## Good to know

- sms checks for a newer release every time it starts and asks before updating (`sms update` any time;
  `SMS_NO_UPDATE=1` turns the check off). The Linux AppImage updates the AppImage file itself (its
  folder must be writable).
  After an update the command runs again in the new sms; on Windows, when the new one can only go in
  once sms closes, start sms again yourself. Updating from 0.12.0 or older, the old sms may go on with
  your command and fail once (0.10.6: "invalid type: map, expected a sequence"): run it again.
- `sms check [code]` lists what is out of sync without downloading; `--files` (also on `sms enable`)
  lists every path, and for game files the host's hash and yours. `--json` always includes them.
- Game files that differ from the host's come from the host, and can be most of the game (another
  Skyrim version, edition or language). The check says which. To keep your own, untick them in the tree,
  or `sms setup --keep-yours "Data/Skyrim - Textures*.bsa"` (paths or `*` patterns; `--sync-yours all`
  undoes it). Missing ones always come. Keeping your own exe or `.esm` files can break co-op; the
  texture, mesh and sound BSAs only change how things look and sound. Steam's "Verify integrity of game
  files" makes yours Steam's again.
- `sms status` shows what is set up and enabled; `sms clean` frees space from old versions; `sms clean --downloads` also deletes the downloaded archives once they are unpacked.
- `sms setup --speed-limit 5` keeps downloads under 5 MB a second (0 for no limit); `--downloads` and
  `--unpacks` set how many mods download and unpack at once. The window's Setup has the same three. All three can change while a download runs (the window's fields,
  or `sms setup ...` in another terminal): it follows within a second.
- The licensed game files a friend is missing or has in another version come from the host while the pack
  is on (`sms host` running), and their own come back on `sms disable`: `SkyrimSE.exe`, the `.esm` files,
  the game's `.bsa` files and the Creation Club files (`cc*.esm`/`.esl`/`.bsa`, `_ResourcePack.esl`/`.bsa`, and
  `Skyrim.ccc`, which lists them). Steam's and Bink's DLLs (`steam_api64.dll`, `bink2w64.dll`) never travel:
  those must match. Each player keeps their own language: the game's text is in every language already, and
  the voice BSA (`Skyrim - Voices_en0.bsa`, `_de0`, …) is never in the pack.
- Respect mod permissions: share with friends only.

## Build

```sh
cargo build --release   # target/release/sms
cargo test
```

GPL-3.0-or-later.
