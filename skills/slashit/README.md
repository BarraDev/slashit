# SlashIt Agent Skill

`SKILL.md` teaches a coding agent to use the `slashit` command-line client: list
projects and Tasks, read a Task, and create, queue or move one. It never records
a human decision. The folder is self-contained: copy or link the whole
`slashit/` folder and the skill works without the rest of the repository.

Before installing the skill, install SlashIt and make sure the `slashit` command
exists. See <https://github.com/BarraDev/slashit/blob/main/docs/installation.md>.
The `.deb` and `.rpm` packages include the command. The AppImage, macOS and
Windows installers do not.

Check the client and the running instance:

```bash
slashit --help     # the command exists
slashit ping       # an instance answers, and on which endpoint
```

If `ping` reports that nothing answers, start the SlashIt desktop app or the
`slashitd` daemon, then run it again.

## Install for your agent

The directory name must stay `slashit`, the same as `name` in `SKILL.md`. Each
tool loads a skill from its user skills directory and decides when to use it from
the `description` in the frontmatter.

Run these from the root of a checkout of this repository.

| Tool | User skills directory | Install |
|---|---|---|
| Codex | `~/.codex/skills/<name>/SKILL.md` | `mkdir -p ~/.codex/skills && cp -r skills/slashit ~/.codex/skills/slashit` |
| Claude Code | `~/.claude/skills/<name>/SKILL.md` | `mkdir -p ~/.claude/skills && ln -s "$PWD/skills/slashit" ~/.claude/skills/slashit` |
| OpenCode | `~/.config/opencode/skills/<name>/SKILL.md` | `mkdir -p ~/.config/opencode/skills && cp -r skills/slashit ~/.config/opencode/skills/slashit` |

Notes:

- Claude Code accepts a symlink, so the skill follows the checkout when it is
  updated. The other two copy the folder, so copy it again after an update.
- Codex CLI 0.178.0 also lists skills from `~/.agents/skills/<name>/SKILL.md`.
  Use either path.
- If a skill is not picked up on its own, name it in the prompt, for example
  `$slashit` in Codex or `@slashit` in OpenCode, or restart the tool.

## Agent-setup prompt

Paste this into a coding agent to install and check the skill. Replace `<TOOL>`
with `Codex`, `Claude Code` or `OpenCode`.

```text
Install the SlashIt Agent Skill for <TOOL> from https://github.com/BarraDev/slashit,
using only the folder skills/slashit. Copy the folder to <TOOL>'s user skills
directory as a folder named slashit (Codex: ~/.codex/skills; Claude Code:
~/.claude/skills; OpenCode: ~/.config/opencode/skills). Do not edit any other
configuration file. Then confirm that the copied SKILL.md has a name and a
description in its frontmatter. Run `slashit --help` to check that the client
exists. If it does not, tell me to install SlashIt first, and do not try to
install it yourself. Run `slashit ping` to check for a running instance. Do not
create, move, queue or change any Task while you check. Report what you
installed, where, and what the checks showed.
```

## Checking an installed copy

From the copied folder, confirm the frontmatter and the public links:

```bash
head -n 4 ~/.codex/skills/slashit/SKILL.md   # or your tool's path
grep -n '](' ~/.codex/skills/slashit/SKILL.md # links should be https:// URLs
```

The skill does not link to files in this repository, so it still works if the
folder is copied on its own.
