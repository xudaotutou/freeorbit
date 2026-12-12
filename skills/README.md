# Skills

A skill is a directory with a `SKILL.md` in it: a name, a one-line description, and whatever
instructions and scripts the task needs. Nothing here is loaded into the model's prompt — the
host indexes this directory once per run to `<session>/skills/index.json`, and the model
decides whether a task matches one and reads it itself.

```
skills/
  deploy/
    SKILL.md          # frontmatter: name, description; then the instructions
    scripts/rollout.sh
  jj/
    SKILL.md          # local Jujutsu history: jj is present, git is not, no remote
```

`jj/` is the only skill shipped with the repository: it tells the model that in the toolbox
image (the shipped runtime plus jj) `jj` is present, `git` is not, and there is no remote —
local history only, with publishing left outside the sandbox
([ADR 0007](../docs/adr/0007-tools-and-verification.md)). The `deploy/` entry above is the
shape of a skill, not a shipped one.

`SKILL.md` frontmatter is plain lines, not full YAML:

```
---
name: deploy
description: Roll a service out to staging and verify the health endpoint
---
```

The directory is mounted **read-only** into the agent container (`SKILLS_DIR` in
`deploy/compose.yaml`, `ORBIT_SKILLS` in the runtime). A skill is data the model reads, never
something it edits — an editable skill would be a write surface with no owner.

Skills cost nothing until used: the index is one small JSON file, and the prompt mentions it
in a single line. That is deliberate — a catalog injected into every request is the one
efficiency mistake this project measured other harnesses making (see `bench/COMPARE.md`).
