<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="website/static/brand/olo-logo-on-dark.png">
    <img src="website/static/brand/olo-logo.png" alt="Olo Desktop" width="360">
  </picture>
</p>

<p align="center"><b>A Linux desktop in the spirit of BeOS.</b></p>

<p align="center">
  <a href="#visual-changelog">Visual Changelog</a> ·
  <a href="#desktop-and-windowing">Desktop</a> ·
  <a href="#built-for-coding-agents">Coding Agents</a> ·
  <a href="#native-rust-apps">Apps</a> ·
  <a href="#users-guide">User’s Guide</a> ·
  <a href="#install">Install</a> ·
  <a href="#build-from-source-and-hacking">Hacking</a>
</p>

Olo is a Wayland window server and more than two dozen native Rust apps built on one shared kit. It pairs yellow window tabs, Deskbar, spatial folders in Tracker, and per-window menu bars with built-in tools for coding agents, remote build hosts, and pooled API quotas. Apps skip drawing when nothing on screen has changed, and upgrades install in place while your windows stay open.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/desktop-dark-1920.webp">
    <img src="website/assets/img/desktop-1920.webp" alt="Olo Desktop with Deskbar, Tracker, Calendar, and a live agent workspace">
  </picture>
  <br>
  <sub>Olo Desktop in light and dark modes with Deskbar, spatial Tracker, Calendar, and live agent workspaces.</sub>
</p>

## Visual Changelog

The last five releases, newest first. See [GitHub Releases](https://github.com/benmyles/olo/releases) for full notes and older builds.

<!-- visual-changelog:start -->
<!-- release:start {"tag": "v2027.01.02", "date": "2027-01-02", "title": "Try a change to an OTalk app before you accept it"} -->
### `v2027.01.02` (2027-01-02)

Desktop commands such as `xdg-open` and `notify-send` work again on Rex hosts. This release also fixes a fault in Remote Desktop that could freeze the desktop, a two-way sync that could delete new files and the sign-in to Claude Code in Account Pool.

<table>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2027.01.02/000537-try-a-change-before-you-accept-it.webp" alt="Ask for a change to an OTalk app, then try Claude Code’s draft with example data before you accept it"><br>
<sub>Ask for a change to an OTalk app, then try Claude Code’s draft with example data before you accept it.</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2027.01.02/000536-tables-says-when-your-draft-is-ready.webp" alt="Keep working in Tables while Claude Code writes, and review the draft when it’s ready"><br>
<sub>Keep working in Tables while Claude Code writes, and review the draft when it’s ready.</sub>
</td>
</tr>
</table>
<!-- release:end v2027.01.02 -->

<!-- release:start {"tag": "v2027.01.01", "date": "2027-01-01", "title": "Choose Ladybird or Chromium in Browser"} -->
### `v2027.01.01` (2027-01-01)

Choose Ladybird or Chromium in Browser. Turn on OTalk in Preferences ▸ Experimental to open Draw, Paint, Databases and Remote Desktop from Deskbar. An upgrade keeps your unsaved StyledEdit drafts even if the display restarts as a document opens.

<table>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2027.01.01/151400-switch-engines-in-browser-preferences.webp" alt="Browser keeps your tabs and bookmarks when you switch between Ladybird and Chromium"><br>
<sub>Browser keeps your tabs and bookmarks when you switch between Ladybird and Chromium.</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2027.01.01/202340-passwords-asks-before-databases-signs-in.webp" alt="Passwords shows the server and account before you let Databases sign in"><br>
<sub>Passwords shows the server and account before you let Databases sign in.</sub>
</td>
</tr>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2027.01.01/180704-paint-with-named-layers.webp" alt="Paint keeps the boats, lighthouse and sky on separate layers when you save"><br>
<sub>Paint keeps the boats, lighthouse and sky on separate layers when you save.</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2027.01.01/180703-connect-shapes-in-draw.webp" alt="Drag the draft map in Draw and the arrows follow it"><br>
<sub>Drag the draft map in Draw and the arrows follow it.</sub>
</td>
</tr>
</table>
<!-- release:end v2027.01.01 -->

<!-- release:start {"tag": "v2026.12.29", "date": "2026-12-29", "title": "Edit a running OTalk app"} -->
<details>
<summary><strong><code>v2026.12.29</code></strong> (2026-12-29): Edit a running OTalk app</summary>

<br>

Turn on OTalk in Preferences ▸ Experimental to try the new Rex client and apps alongside the originals. Right-click an OTalk window’s title tab and choose Change App ▸ Ask for a Change… to preview an edit while the app runs.

<table>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.29/find-a-waiting-pane.webp" alt="Find a waiting pane"><br>
<sub><b>Find a waiting pane</b><br>In Olo Rex Client (otalk), the Activity tab shows which task needs you and where it stopped.</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.29/watch-a-build-in-rex.webp" alt="Watch a build in Rex"><br>
<sub><b>Watch a build in Rex</b><br>A program can update a native checklist and show its latest screenshot. The header tells you which program receives your reply.</sub>
</td>
</tr>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.29/browse-in-columns.webp" alt="Browse in columns"><br>
<sub><b>Browse in columns</b><br>The OTalk file manager remembers the selected file and shows its details beside the folder.</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.29/sam-and-the-o-rings.webp" alt="Sam and the O Rings"><br>
<sub><b>Sam and the O Rings</b><br>Help Sam past the flying toasters in Sunset Run. Choose Change Game to make a course of your own.</sub>
</td>
</tr>
</table>

</details>
<!-- release:end v2026.12.29 -->

<!-- release:start {"tag": "v2026.12.25", "date": "2026-12-25", "title": "Armada File Manager, Pins v2, Activity search, Remote Desktop and xkb layouts"} -->
<details>
<summary><strong><code>v2026.12.25</code></strong> (2026-12-25): Armada File Manager, Pins v2, Activity search, Remote Desktop and xkb layouts</summary>

<br>

Olo Agent Armada gains full host file operations, Quick Look, Find, whole-history Activity search, Copy Reference, multi-item Activity actions, Agent Pins v2 with bands and comments, and fixes the busy remote terminal disconnect loop. The desktop adds built-in Remote Desktop over RDP, full xkb keyboard layouts with shortcuts by letter, opt-in background work CPU core limits, edge-snap window placement, a Deskbar Bluetooth tray icon, local HTML browsing and hybrid GPU fixes.

<table>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.25/deskbar-bluetooth-in-the-tray.webp" alt="Deskbar: Bluetooth in the tray"><br>
<sub><b>Deskbar: Bluetooth in the tray</b>: Bluetooth has an icon in Deskbar's tray, dim while it's off, with a dot at each side while a device is connected. Its menu turns Bluetooth on or off and connects or disconnects the paired devices, and shows the charge of each connected one, AirPods included. A device says “Connecting…” there until it has connected. If it can't, a notification names it. The icon shows only on the person's own desktop, because an agent's screen has the same Bluetooth adapter.</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.25/browser-html-files-from-this-computer.webp" alt="Browser: HTML files from this computer"><br>
<sub><b>Browser: HTML files from this computer</b>: Type the path of an HTML file in the address bar and Return opens it. The panel shows the path from the home folder. For any other local file it says which files Browser opens, and offers no search, so the path is never sent to the search provider. Open Page… in the File menu is now Open File…, and it is in the ⋮ menu too.</sub>
</td>
</tr>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.25/preferences-performance-background-programs-limi.webp" alt="Preferences ▸ Performance: background programs limited to some cores"><br>
<sub><b>Preferences ▸ Performance: background programs limited to some cores</b>: The Supervisor tab can limit background programs to some of the cores, with a slider for each kind of core the computer has. “Background programs give up their memory first” now covers the whole Background list, where it covered only compilers and linkers. The Scheduler tab names the kept core as Activity Monitor does (CPU 3).</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.25/activity-monitor-background-in-a-process-s-menu.webp" alt="Activity Monitor: Background in a process’s menu"><br>
<sub><b>Activity Monitor: Background in a process’s menu</b>: A program’s menu, and the Process menu, have Background under Priority. It is checked when the program is on the Background list of Preferences ▸ Performance, and choosing it adds the program there or takes it off. While background work isn’t being lowered, adding one offers to turn that on. For a script it names the script, and for a program that a listed one started it says which. A shell and Olo’s own programs can’t be added.</sub>
</td>
</tr>
</table>

</details>
<!-- release:end v2026.12.25 -->

<!-- release:start {"tag": "v2026.12.23", "date": "2026-12-23", "title": "Save All expands to Viewer, Mail and Screenshot, and session end asks first"} -->
<details>
<summary><strong><code>v2026.12.23</code></strong> (2026-12-23): Save All expands to Viewer, Mail and Screenshot, and session end asks first</summary>

<br>

Save All expands to Viewer, Mail and Screenshot, and session end asks first. Log Out, Restart and Shut Down now ask every open app about unsaved work, while Olo Agent Armada raises terminal scrollback to 10,000 lines by default (up to 50,000 per host), fixes reconnect loops after network changes, stabilizes its Agents sidebar and Helm colours, speeds up daemon and remote bridge traffic and makes Agent Screens more reliable. Voice recovers automatically from PipeWire restarts and Bluetooth headset profile switches, alongside reliability and security fixes across Backup, Passwords, StyledEdit, Viewer, Tracker and the desktop.

<table>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.23/helm-s-tiles-use-the-terminal-colours-you-chose.webp" alt="Helm&#x27;s tiles use the terminal colours you chose"><br>
<sub><b>Helm's tiles use the terminal colours you chose</b>: Tiles in Helm now draw a lead's terminal in the scheme set in View ▸ Terminal, as the project view does. Here the desktop is light and terminals are Always Dark. Cedar Market's tile has the dark scheme's ground, text, ANSI colours and cursor. Dock Ledger is waiting for its first picture on the same ground. Billing is stopped, so its message stays in the window's colours. Before, the tiles took the desktop's colours, so terminals set to dark showed on white (issue 219).</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.23/agents-tree-one-grid-and-folds-that-say-what-the.webp" alt="Agents tree: one grid, and folds that say what they hide"><br>
<sub><b>Agents tree: one grid, and folds that say what they hide</b>: Every row in the Agents sidebar now keeps a latch slot, so names line up at each depth and the guides run unbroken. Agents come before terminals and screens, the lead first, then the rows that need someone. A folded row keeps its own state and line, and adds how many rows it hides with the worst of their marks. Where a row would be too deep for the sidebar's width, it stops at the last level that leaves its words room, and its name's tip gives the way to it. A Codex agent at its slow-response menu, or with a reply the provider withheld, now has a line of its own in warning ink.</sub>
</td>
</tr>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.23/agent-screen-logs.webp" alt="Agent Screen logs"><br>
<sub><b>Agent Screen logs</b>: Log Viewer lists each screen's startup, program and recorder logs in its File menu. When names match, their paths distinguish the entries.</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/changelog/v2026.12.23/armada-keeping-less-scrollback-asks-first.webp" alt="Armada: Keeping less scrollback asks first"><br>
<sub><b>Armada: Keeping less scrollback asks first</b>: Fewer lines removes the older lines of every terminal on the host for everyone who uses it, so Armada asks first. Cancel is the default. More lines takes effect at once.</sub>
</td>
</tr>
</table>

</details>
<!-- release:end v2026.12.23 -->
<!-- visual-changelog:end -->

## Desktop and Windowing

Every window carries a yellow tab when active, rolls up on double-click, stacks with other windows into shared tab bars or Tab Bundles, and tiles across seven layouts per workspace.

<table>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/tab-bundles.webp" alt="Tab Bundles"><br>
<sub><b>Tab Bundles</b>: Fold a window group into a filterable, sortable list and drag tabs back out onto the desktop.</sub>
</td>
<td width="50%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/readme/palette-dark.webp">
  <img src="docs/readme/palette-light.webp" alt="Command Palette">
</picture><br>
<sub><b>Command Palette</b>: Press ⌘Space to launch apps, focus open windows, search files, or jump straight to any setting.</sub>
</td>
</tr>
<tr>
<td width="50%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/readme/themes-dark.webp">
  <img src="docs/readme/themes-light.webp" alt="Preferences Themes">
</picture><br>
<sub><b>28 Themes and 6 Icon Sets</b>: Switch live between Classic, Platinum, BeOS, AmigaOS, Aqua, and 23 color schemes.</sub>
</td>
<td width="50%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/readme/backgrounds-dark.webp">
  <img src="docs/readme/backgrounds-light.webp" alt="Preferences Backgrounds">
</picture><br>
<sub><b>4K HDR Wallpapers</b>: Choose per-workspace backgrounds from Olo’s own pack and classic system patterns, each with HDR gain maps.</sub>
</td>
</tr>
</table>

## Built for Coding Agents

Olo Agent Armada runs persistent trees of Claude Code, Codex, Antigravity, and Pi agents locally or on remote hosts, backed by isolated virtual desktops and a shared quota proxy.

<table>
<tr>
<td width="50%" align="center" valign="top">
<img src="docs/readme/armada-agent.webp" alt="Olo Agent Armada Agent tab"><br>
<sub><b>Olo Agent Armada</b>: Follow live terminals, answer approval prompts inline, lock terminals, and cycle message history.</sub>
</td>
<td width="50%" align="center" valign="top">
<img src="docs/readme/armada-activity.webp" alt="Olo Agent Armada Activity tab"><br>
<sub><b>Project Activity and Pins</b>: Track every agent turn, file upload, job failure, and shared pin across local and remote hosts.</sub>
</td>
</tr>
<tr>
<td width="50%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/app-agent-screens-dark-2x.webp">
  <img src="website/assets/img/app-agent-screens-light-2x.webp" alt="Agent Screens">
</picture><br>
<sub><b>Agent Screens</b>: Give each agent its own Wayland desktop to drive browsers and GUI apps without touching your pointer or keyboard.</sub>
</td>
<td width="50%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/app-token-pool-dark-2x.webp">
  <img src="website/assets/img/app-token-pool-light-2x.webp" alt="Token Manager">
</picture><br>
<sub><b>Token Manager</b>: Share Claude Code and Codex subscriptions behind a local proxy with live quota meters and automatic failover.</sub>
</td>
</tr>
</table>

## Native Rust Apps

Every app shares the same Rust widget kit, keyboard profiles, light, dark, and night modes, and pixel-exact scaling at 1×, 1.25×, 1.5×, 1.75×, and 2×.

<table>
<tr>
<td width="33%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/app-tracker-dark-2x.webp">
  <img src="website/assets/img/app-tracker-light-2x.webp" alt="Tracker">
</picture><br>
<sub><b>Tracker</b>: Spatial folders, columns, Quick Look previews, and live Find.</sub>
</td>
<td width="33%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/app-terminal-dark-2x.webp">
  <img src="website/assets/img/app-terminal-light-2x.webp" alt="Terminal">
</picture><br>
<sub><b>Terminal</b>: Colored tab groups, git worktrees, and live agent tab titles.</sub>
</td>
<td width="33%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/app-styled-edit-dark-2x.webp">
  <img src="website/assets/img/app-styled-edit-light-2x.webp" alt="StyledEdit">
</picture><br>
<sub><b>StyledEdit</b>: Rich text, Markdown, code highlighting, and Word/PDF export.</sub>
</td>
</tr>
<tr>
<td width="33%" align="center" valign="top">
<img src="docs/readme/mail.webp" alt="Mail"><br>
<sub><b>Mail</b>: Native client for Gmail, Fastmail, and any IMAP/SMTP server with All Inboxes.</sub>
</td>
<td width="33%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/app-calendar-dark-2x.webp">
  <img src="website/assets/img/app-calendar-light-2x.webp" alt="Calendar">
</picture><br>
<sub><b>Calendar</b>: Lossless CalDAV, Google, and Fastmail sync with Deskbar events.</sub>
</td>
<td width="33%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/app-passwords-dark-2x.webp">
  <img src="website/assets/img/app-passwords-light-2x.webp" alt="Passwords">
</picture><br>
<sub><b>Passwords</b>: Encrypted vault, passkeys, TOTP, SSH agent, and 1Password sync.</sub>
</td>
</tr>
<tr>
<td width="33%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/readme/camera-dark.webp">
  <img src="docs/readme/camera-light.webp" alt="Camera">
</picture><br>
<sub><b>Camera</b>: Capture photos and videos with live preview, timer, and camera picker.</sub>
</td>
<td width="33%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/app-activity-dark-2x.webp">
  <img src="website/assets/img/app-activity-light-2x.webp" alt="Activity Monitor">
</picture><br>
<sub><b>Activity Monitor</b>: Live CPU, GPU, disk, network, sensor, and Supervisor views.</sub>
</td>
<td width="33%" align="center" valign="top">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="website/assets/img/app-doctor-dark-2x.webp">
  <img src="website/assets/img/app-doctor-light-2x.webp" alt="Olo Doctor">
</picture><br>
<sub><b>Olo Doctor</b>: Ranks driver, disk, backup, and service issues with one-click fixes.</sub>
</td>
</tr>
</table>

Also included: **Browser**, **To-Do**, **Phone** (iPhone and Android over Bluetooth), **Telegram**, **Weather**, **Screenshot** and MP4 screen recording, **DiskBackup**, **Drive Setup**, **Disk Usage**, **OS Updates** (DNF5 and pacman), **Log Viewer**, **Speed Test**, **Kache**, **DeskCalc**, **Viewer**, **Notifications**, and 29 **Preferences** panels.

## User’s Guide

<p align="center">
  <a href="https://olo-desktop.com/assets/manual.html">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/readme/users-guide-dark.webp">
      <img src="docs/readme/users-guide-light.webp" width="840" alt="The User’s Guide to Olo open-book manual">
    </picture>
  </a>
  <br>
  <sub><b><a href="https://olo-desktop.com/assets/manual.html">Open the User’s Guide to Olo →</a></b> · Plain Markdown edition for coding agents: <a href="website/assets/manual.md">website/assets/manual.md</a></sub>
</p>

The interactive [User’s Guide to Olo](https://olo-desktop.com/assets/manual.html) covers keyboard shortcuts, tiling layouts, Deskbar meters, Agent Armada workflows, every native app, and all 29 Preferences panels.

## Install

Olo requires **Fedora Workstation 44+** or **Arch Linux / CachyOS** on `x86_64`, **9 GiB free** in your home folder, a **3D-capable GPU**, and a regular user account (do not run as `root`). Olo installs beside GNOME or SDDM without replacing them, and upgrades in place from Deskbar’s tray.

```sh
curl -fLO https://github.com/benmyles/olo/releases/latest/download/olo-installer-x86_64 &&
    chmod +x olo-installer-x86_64 && ./olo-installer-x86_64
```

Pass `--console` on minimal or headless installs, or `--login-screen` and `--boot-splash` to add Olo’s login screen and Plymouth theme. Log out and choose **Olo Desktop** at the login screen to start.

**Fedora 44.** If the installer closes before the license screen and
the terminal shows `LLVM ERROR` with `X86ISD::MGATHER`, update the
graphics packages. Then run the installer again as your regular user.

```sh
sudo dnf upgrade mesa-vulkan-drivers mesa-dri-drivers llvm-libs &&
    ./olo-installer-x86_64
```

**Standalone Olo Agent Armada** runs on any `x86_64` Wayland Linux desktop (glibc 2.39+):

- Desktop AppImage: [`Olo-Agent-Armada-x86_64.AppImage`](https://github.com/benmyles/olo/releases/latest/download/Olo-Agent-Armada-x86_64.AppImage)
- Static host binaries: [`olo-armadad-linux-x86_64`](https://github.com/benmyles/olo/releases/latest/download/olo-armadad-linux-x86_64), [`oa-linux-x86_64`](https://github.com/benmyles/olo/releases/latest/download/oa-linux-x86_64), [`olo-armadad-linux-aarch64`](https://github.com/benmyles/olo/releases/latest/download/olo-armadad-linux-aarch64), [`oa-linux-aarch64`](https://github.com/benmyles/olo/releases/latest/download/oa-linux-aarch64)

Olo is beta software developed mainly on a Lenovo ThinkPad P1 Gen 9. On other hardware, run the `olo-hardware` skill ([docs/skills/olo-hardware/SKILL.md](docs/skills/olo-hardware/SKILL.md)) with your coding agent to add support for your machine’s displays, fans, keys, and drivers.

## Build from Source and Hacking

Build from source on Fedora 44/45 (Workstation or Silverblue), Arch Linux, or CachyOS (`x86_64` or `aarch64`):

```sh
git clone https://github.com/benmyles/olo && cd olo && tools/setup.sh
```

Follow [GitHub issues](https://github.com/benmyles/olo/issues) for known problems and planned work. Labels such as `olo: designing`, `olo: in progress` and `olo: released` show where an issue stands. When a release ships, the open `Next release` [milestone](https://github.com/benmyles/olo/milestones) takes the release tag as its name and closes.

Outside contributors can work in a fork and open a pull request against `benmyles/olo`. The lead integrates the parts Olo needs and coordinates any follow-up changes. The Olo team works in one shared checkout, usually on `main`. The lead reviews and commits locally on the working branch. See the [development workflow](.claude/skills/olo-development/SKILL.md) for working with agents.

Read [docs/HACKING.md](docs/HACKING.md) for layout rules, headless testing (`tools/dev/tsession`), and release publishing, [The Olo Book](docs/OLO-BOOK.md) for the Rust kits, [docs/journal](docs/journal) for visual change history, and [docs/BRAND.md](docs/BRAND.md) for brand assets. Olo is released under the MIT License ([LICENSE](LICENSE)).
