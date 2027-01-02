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
  rebased onto it at each sync. It holds `tools/dev/fork-sync`
  and its `tools/dev/fork-fixes`, `tools/dev/sweep-target`, this file, the notes about this computer in
  AGENT-NOTES, and Deskbar's "List running
  applications" setting (`deskbar.list_apps`, in Preferences ▸ Deskbar).
  Upstream declined the setting with the Shelf in pull request #49.
  Turned off, Deskbar leaves the list of running apps to the Shelf.
  Upstream removed its commit and push hooks on 2026-12-27, and with
  them the fork's change to the pre-commit hook, which formatted only
  the lines a commit changed. Format your own lines by hand now
  (AGENT-NOTES says how), so upstream's lines stay as upstream has them.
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
   merge, resolve it, commit it, and run `fork-sync` again with `bash
   <(git show fork-only:tools/dev/fork-sync)`, because the tree has no
   `tools/dev/fork-sync` until `fork-only` is merged in. Git rerere
   records the resolution and repeats it at later syncs, and
   `fork-sync` names the merges where it did. Run those branches' tests
   after the build, because rerere repeats a resolution's text even
   when the code around it has changed. Rebase a pull request branch
   only when upstream asks for it, or when the branch changes anyway
   for a review. Floris chose this on 2026-12-20, when #135, #149 and
   #150 conflicted with upstream's `main`. This checkout keeps rerere's
   resolutions for 180 days (`gc.rerereResolved`), where git's default
   is 60, because a pull request can stay open that long.

   When one of those tests fails because of the merge, fix it as part
   of that merge's resolution, so that rerere repeats the fix at the
   next sync. A commit on top of `local` is lost then. On 2026-12-28
   upstream's test of the window menu expected Rename Window… to be
   followed by a separator, and `private-window-controls` puts Private
   there. Rebuilding `local` in the checkout would give every file a
   new time and make the next release build compile everything again,
   so record the fix in a worktree instead (with
   `GIT_LFS_SKIP_SMUDGE=1` set throughout):
   1. `git worktree add --detach /var/tmp/olo-resync-tree COMMIT`,
      where COMMIT is `local`'s commit just before that branch's merge.
   2. In the worktree, merge the branch as `fork-sync` does. Rerere
      stages its earlier resolution.
   3. Run `git checkout -m FILE` and `git rerere forget FILE`, put the
      fixed file in place, then `git add FILE` and commit. Git answers
      "Recorded resolution".
   4. Merge the remaining branches as `fork-sync` does, and check that
      `git diff local HEAD` shows only the fix.
   5. In the checkout, with the fixed file already in the working
      tree, run `git reset --soft` to the worktree's last commit, then
      `git add FILE`. Remove the worktree.

   Rerere records only files that conflicted. Code that merges without
   a conflict can still fail to compile, because upstream changed
   something the branch uses. Put the fix for such a file in
   `tools/dev/fork-fixes/BRANCH.patch` on `fork-only`, as `git diff`
   prints it, and `fork-sync` applies it as part of that branch's merge.
   It stops when a patch no longer applies. Remove the patch when
   upstream merges the branch. On 2027-01-01 upstream had removed
   Viewer's `pdfwork::write_atomic` and given
   `Request::ConfigureOutput` a `mode_preview`, and `present` used both
   in files of its own. A test that `private-windows` adds to wlproxy
   failed to compile too, which only the test build showed. To record such a fix after the build, follow the
   steps above, with `git apply --index` and `git commit --amend` in
   place of step 3.

   A word that upstream and a pull request branch both add to the
   catalogs sits in a different place in each side's `en.txt`. Keeping
   both sides' words in a catalog conflict then leaves that key twice,
   with two translations in every catalog. `words missing` doesn't
   report it, and upstream's own `en.txt` passes `the_catalogs` with
   "{} to {}" twice. After resolving a catalog conflict, run `sort
   data/words/en.txt | uniq -d` and drop the pull request's copy of each
   new key. On 2026-12-29 Viewer's "Show Keys" (`present`) met Rex
   Client's.

   Each run of `fork-sync` fetches again, so upstream can move between
   runs. A merge that rerere resolved on one run can then stop on the
   next, at a conflict rerere hasn't seen. Resolve it like any other.
2. Look at `df -h /`: AGENT-NOTES says how much room a release build
   takes here. Then build what the session runs, in release, with three
   jobs (AGENT-NOTES says why): `choom -n 1000 -- nice -n 10 cargo build
   --release -j 3 --message-format=json-render-diagnostics
   $(tools/dev/fork-sync --packages) > target/units-build.json`.
   `tools/install-session.sh` builds the whole workspace, which this
   disk has no room for. Compile the tests of what changed (`cargo test
   --release -j 3 --no-run --message-format=json-render-diagnostics -p
   PKG > target/units-tests.json`) and run them. Then run the build
   again, before any sweep: compiling the tests of some packages
   replaces programs in `target/release` with ones built for those
   packages alone, and the session would offer those. On 2027-01-02 it
   replaced ten. Last, run `tools/dev/sweep-target --remove`. It keeps
   what the two `units` files name, so run it only once both are from
   this sync.

   app_server, Rex and Armada compile near the end and take up to 5 GB
   of memory each. With other sessions running their tests, three jobs
   ran this Mac short of memory twice on 2027-01-02. Two jobs finished
   the whole build in 28 minutes and left at least 3.3 GB. Look at
   `free -m` first, and use `-j 2` when other sessions are busy.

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
   --force-with-lease fork fork-only local`, and each rebased pull
   request branch, which updates its pull request. Git LFS's standard
   pre-push hook uploads the large files first.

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
