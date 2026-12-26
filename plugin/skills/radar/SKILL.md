---
name: radar
description: Find work in parallel worktrees that will not fit together, above all what Git merges without a conflict. Use before merging a worktree or while several agents edit one repository.
---

# fox radar

Run `fox radar --mine` in the checkout you work in. It compares this checkout, uncommitted files included, with the main checkout and the other worktrees. Exit 3 means at least one certain conflict.

| Row | What happened | What to do |
|---|---|---|
| `stale_call` | One side changed, renamed or removed a definition; the other added a call to the old one | Read both places. Adapt the call if it is yours; else tell whoever owns it |
| `duplicate_definition` | Both sides added the same name | Keep one, or rename yours |
| `same_definition` | Both sides changed one definition | Agree on who changes it before either side goes on |
| `changed_callee` | One side changed a function that the other side's changed function calls | Read the new body and check that your caller still holds |

- `certain` rows are proven from the index. Confirm a `guess` in the source before you act on it.
- Edit only your own checkout. Reach another agent through your harness, or post it with `fox mem post --kind request`.
- `fox radar BRANCH` compares with a branch that has no worktree. `--json` prints one object.

## Watch

`fox radar --watch` prints one line for each new certain conflict and nothing else. In an interactive Claude Code session this skill has started it, and its lines arrive as notifications. Elsewhere, run it as a background command and stop it with Ctrl-C or SIGTERM.
