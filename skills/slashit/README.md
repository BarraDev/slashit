# SlashIt Agent Skill

`SKILL.md` teaches a coding agent how to use the `slashit` command-line client
to list projects and tasks, read them, and create, queue or move them. It never
records a human decision. Install the SlashIt app first (see
[docs/installation.md](../../docs/installation.md)) so the `slashit` command
exists and a SlashIt instance is running.

The folder is `skills/slashit/`. Its directory name must stay `slashit`, the
same as the `name` in `SKILL.md`. Copy or link the whole folder into the tool's
skills directory. Each tool reads `SKILL.md` and uses its `description` to decide
when to load the skill.

## Codex

Codex reads user skills from `~/.codex/skills/<name>/SKILL.md`.

```bash
mkdir -p ~/.codex/skills
cp -r skills/slashit ~/.codex/skills/slashit
```

Verified on a live machine with codex-cli 0.178.0. Codex's documentation also
names `~/.agents/skills/<name>/SKILL.md`; that location is not what was checked
here. Newer Codex releases can match skills by name only, so invoke the skill
explicitly with `$slashit` when it does not load on its own.

## Claude Code

Claude Code reads personal skills from `~/.claude/skills/<name>/SKILL.md`.
A symlink to a shared copy works, so you can keep one checkout and link it:

```bash
mkdir -p ~/.claude/skills
ln -s "$PWD/skills/slashit" ~/.claude/skills/slashit
```

## OpenCode

OpenCode reads user skills from `~/.config/opencode/skills/<name>/SKILL.md`.

```bash
mkdir -p ~/.config/opencode/skills
cp -r skills/slashit ~/.config/opencode/skills/slashit
```

OpenCode lists a skill to the model only when it has a `description`, which this
skill sets.
