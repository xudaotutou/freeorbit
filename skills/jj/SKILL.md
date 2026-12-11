---
name: jj
description: Record and inspect your changes with Jujutsu in this sandbox; local only, no git binary, no remote, no clone/fetch/push
---
# Jujutsu (jj) in this sandbox

Use `jj` for local version control while you work. It is the only version-control tool here,
and it is deliberately cut off from remotes: treat it as a scratch history of your own
changes, not as a way to obtain or publish code.

## What is and is not available

- `jj` 0.48.0 is at `/usr/local/bin/jj`. Bash and a CA trust store are all else there is.
- There is **no git binary**: `command -v git` prints nothing and running `git` fails. Do not
  try to install it or to shell out to it.
- There is **no remote** and no credential. `jj git clone`, `jj git fetch` and `jj git push`
  shell out to git and fail; `jj git remote add` has no endpoint it could reach. Do not try
  them: the gateway is the only thing that holds credentials and it does not proxy git.
- Everything else jj does is native and offline: `status`, `log`, `diff`, `describe`, `new`,
  `commit`, `absorb`, `squash`, `undo`. Network access is not needed for any of them.
- The identity is baked in: `JJ_USER=agent`, `JJ_EMAIL=agent@localhost`. Do not configure it.
- Commands run without a TTY. Always pass `-m` to `describe`/`new`/`commit`; without it jj
  opens an editor and fails with `Standard input is not a terminal`.

## Is there a repo?

Run `jj status` first.

- It prints a working-copy line: you are in a repo, continue below.
- It says `There is no jj repo in ...`: you are in a plain directory or in a disposable
  workspace copy. A disposable workspace copies the worktree and keeps a `.git/` if the
  source had one (git history can be the task), but it never copies jj's `.jj/` — that
  metadata is machine-local. Whatever metadata you create is ignored by the host's diff, so
  it cannot pollute the changes a person reviews. Initialise a local repo in place with
  `jj git init --colocate .`: it works without a git binary (jj's own git backend writes
  `.jj/` and `.git/`) and imports an existing `.git/` if one is present, so a copied git
  history becomes visible to `jj log`.

## Record your work

The loop, in order:

1. `jj describe -m "what this change is"` — name the change you are working in. The working
   copy (`@`) always exists; describing it is how you make it meaningful.
2. Edit files.
3. `jj status` — list what changed; `jj diff` — show the exact hunks.
4. `jj new -m "next step"` — start the next change on top of the current one; the old one is
   now its parent (`@-`). Use this to split unrelated work into separate commits.
5. `jj absorb` — fold each hunk of the working copy into the mutable ancestor commit whose
   lines it touches. It prints the revisions it changed (`Absorbed changes into 1
   revisions`). New files and hunks whose origin is ambiguous stay in the working copy — that
   is the intended result, not an error. Run `jj status` afterwards: what remains is genuinely
   new work.
6. `jj commit -m "message"` — shortcut for `jj describe -m` plus `jj new`, for when you just
   want to close the current step and keep working.

If `absorb` is not the right tool, `jj squash` moves the working-copy changes into its parent
(`jj squash --into <revset>` targets a specific commit). `jj undo` reverts the last jj
operation, and `jj op log` / `jj op restore <op-id>` walk the operation history — useful when
a rebase or absorb did something you did not want in a throwaway box.

## Read your history

- `jj log` — the graph. `@` is the working copy, `@-` its parent, `◆`/`○` are mutable and
  immutable commits. Each entry shows change id, author, timestamp, commit id, then the
  description.
- `jj log -r @` or `jj log -r @-` — one revision only. `-r` takes any revset, e.g.
  `jj log -r '::@'` for everything leading to the working copy.
- `jj show @` — the working copy's metadata and diff; `jj show @-` for the parent.
- `jj diff` — working copy against its parent: this is what the host's workspace diff will
  contain when the session ends.
- `jj diff -r @-` — the changes in the parent commit. `jj diff --from <rev> --to <rev>` —
  differences between two revisions.
- `jj file list` — every path the repo tracks.
- The first token of a log line is the change id. It is stable across rewrites; commit ids are
  not. Refer to revisions by change id (`jj show <change-id>`) rather than commit id.
