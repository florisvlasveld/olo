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
  upstream has them, and leaves a merge commit alone), this file, the
  notes about this computer in AGENT-NOTES, and Deskbar's "List running
  apps" setting (`deskbar.list_apps`, in Preferences ▸ Deskbar ▸ Layout).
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
   longer merge cleanly (rebase those onto `origin/main`), rebases
   `fork-only`, and makes `local` again. It needs a clean working tree,
   so stash an uncommitted change first and bring it back after. Git's
   "Auto-merging FILE" lines name files both sides changed. They aren't
   conflicts: `fork-sync` stops at a conflict and says so.
2. Look at `df -h /`: AGENT-NOTES says how much room a release build
   takes here. Then build what the session runs, in release:
   `cargo build --release $(tools/dev/fork-sync --packages)`.
   `tools/install-session.sh` builds the whole workspace, which this
   disk has no room for. Run the tests of what changed, then
   `tools/dev/sweep-target --remove`.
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
requests, so decline it while `local` has one you use. It also loses
`fork-only`'s Deskbar setting: upstream's app_server leaves `list_apps`
out when it next saves `~/.config/olo/app_server.json`, so untick "List
running apps" again once `local` is back. Programs kept in
repositories of their own, such as the Shelf, keep working with either.
