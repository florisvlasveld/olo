# Floris's fork

This checkout holds Floris's fork of Olo (`fork`,
florisvlasveld/olo) beside upstream (`origin`, benmyles/olo). This file
and what it describes are on the fork only, on the `fork-only` branch.

## Branches

- **`main`** on the fork is upstream's `main`, unchanged. Nothing is
  committed on it.
- **One branch for each pull request** to upstream, made from
  `origin/main` and holding only its own change, so upstream can merge it
  as it is. Merged ones are deleted.
- **`fork-only`**: what only the fork has, as commits on `origin/main`,
  rebased onto it at each sync. It holds `tools/dev/fork-sync`,
  `tools/dev/sweep-target`, the pre-commit hook's change (it formats
  only the lines a commit adds or changes, so upstream's lines stay as
  upstream has them, leaves a merge commit alone, and refuses a commit
  when formatting those lines left a file that no longer parses or lost
  a brace, which rustfmt's `--file-lines` can do), this file, the
  notes about this computer in AGENT-NOTES, and Deskbar's "List running
  applications" setting (`deskbar.list_apps`, in Preferences ▸ Deskbar).
  Upstream declined the setting with the Shelf in pull request #49.
  Turned off, Deskbar leaves the list of running apps to the Shelf.
- **`local`**: `origin/main` with each open pull request's branch and
  `fork-only` merged in. This computer builds and runs it. It is made
  again at each sync, so nothing is committed on it directly.

New work starts on a branch from `origin/main` when it may go upstream,
and on `fork-only` when it is only for Floris's Olo. An app for Olo that
upstream doesn't take goes in a repository of its own, built against
Olo's releases, as the Shelf did (florisvlasveld/olo-shelf; upstream
declined it in pull request #49).

This checkout's git config lists the branches mixed into `local` besides
`fork-only` (`git config --get-all olo.mix`; `git config --add olo.mix
BRANCH` and `git config --unset olo.mix BRANCH` change the list), and
has `rerere` on, so a conflict resolved at one sync is resolved the same
way at the next.

## Keeping up with upstream

1. Run `tools/dev/fork-sync`. It fetches both remotes, says which
   branches upstream has merged (take those off the list) and which no
   longer merge cleanly, rebases `fork-only`, and makes `local` again.
   It needs a clean working tree, so stash an uncommitted change first
   and bring it back after. Git's "Auto-merging FILE" lines name files
   both sides changed. They aren't conflicts: `fork-sync` stops at a
   conflict and says so.

   A pull request branch that no longer merges cleanly stays as it is.
   Upstream merges the head it reviewed into a branch of its own and
   resolves conflicts there, and it doesn't ask contributors to rebase.
   A rebase would also replace commits upstream has already read. So
   resolve the conflict in `local` alone: when `fork-sync` stops at the
   merge, resolve it, commit it with `git commit --no-verify`, and run
   `fork-sync` again with `bash <(git show
   fork-only:tools/dev/fork-sync)`. Until `fork-only` is merged in, the
   tree has neither `tools/dev/fork-sync` nor the fork's hooks. The
   hooks are links into the tree, so a plain commit runs upstream's
   pre-commit, which formats whole files and starts the layout lint. On
   2026-12-22 it reformatted 17 of upstream's files, and its lint build
   took 3 GB of disk before it was stopped. `fork-sync` commits its own
   merges with `--no-verify` too. Git rerere
   records the resolution and repeats it at later syncs, and
   `fork-sync` names the merges where it did. Run those branches' tests
   after the build, because rerere repeats a resolution's text even
   when the code around it has changed. Rebase a pull request branch
   only when upstream asks for it, or when the branch changes anyway
   for a review. Floris chose this on 2026-12-20, when #135, #149 and
   #150 conflicted with upstream's `main`. This checkout keeps rerere's
   resolutions for 180 days (`gc.rerereResolved`), where git's default
   is 60, because a pull request can stay open that long.
2. Look at `df -h /`: AGENT-NOTES says how much room a release build
   takes here. Then build what the session runs, in release, with three
   jobs (AGENT-NOTES says why): `choom -n 1000 -- nice -n 10 cargo build
   --release -j 3 $(tools/dev/fork-sync --packages)`.
   `tools/install-session.sh` builds the whole workspace, which this
   disk has no room for. Run the tests of what changed (`cargo test
   --release -j 3 -p PKG`), then `tools/dev/sweep-target --remove`.

   `--packages` only names packages the session already has programs
   from, so it leaves out an app upstream has just added. The sync and
   `--packages` both list such packages. Ask Floris about each one.
   To install one, add its `-p PACKAGE` to the build once. To go
   without it, run `git config --add olo.skip PACKAGE`, and neither
   lists it again. Upstream's Olo Browser (packages `olo-browser` and
   `olo-browser-engine`) can't run here yet. Its Ladybird engine ships
   only for x86_64, and a release build without
   `OLO_BROWSER_SIGNING_PUBLIC` refuses any engine.
3. Install the build. The session watches `target/release`
   (`~/.local/share/olo/build-dir`), and Deskbar's tray offers the build
   once it has finished. Its Upgrade installs the newer programs and
   reloads in place, and `olo-session upgrade build` does the same from
   a shell.
4. Push: `git push fork origin/main:main`, then `git push
   --force-with-lease fork fork-only` and `local`, one at a time (the
   pre-push hook takes one commit a push), and each rebased pull request
   branch, which updates its pull request. The pre-push checks need
   more room than this disk has, so push with `OLO_SKIP_UI_LINT=1`.

Deskbar's tray also offers upstream's releases from GitHub. Installing
one replaces the build of `local` with upstream's, without the open pull
requests, so decline it while `local` has one you use. Sync instead: a
new upstream release is the cue for the steps above. Installing it also
loses `fork-only`'s Deskbar setting: upstream's app_server leaves
`list_apps` out when it next saves `~/.config/olo/app_server.json`, so
untick "List running apps" again once `local` is back. Programs
kept in repositories of their own, such as the Shelf, keep working with
either.

## What the session installs

The session offers whatever release build `target/release` holds,
whichever branch it was built from. When the person upgrades, it also
copies `data/words` and the icons from the branch checked out at that
moment. So build in release for the session only with `local` checked
out, after `tools/dev/fork-sync`, and keep `local` checked out until the
upgrade is done. A release build of `main` or of a pull request branch
made here is offered in Deskbar's tray like any other, and installing it
takes away everything `local` adds. On 2026-12-16 Floris told an agent
working on `main` that upstream had a new release. The agent built
`main` in release here, the session installed it, and Deskbar listed the
running applications again beside the Shelf.

This file and the rest of the fork's rules exist only on `fork-only` and
`local`, so an agent on `main` or on a pull request branch never sees
them. `CLAUDE.local.md` at the top of the checkout is untracked (it is
listed in `.git/info/exclude`), so every branch has it, and Claude Code
reads it at the start of every session. It says that the desktop runs
`local`, that release builds for the session come from `local` alone,
and that agents read this file with `git show fork-only:docs/FORK.md`.
Keep it that short, and keep the rules in this file.
