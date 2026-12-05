# Attempts log

One file per deviation (`<deviation-id>.md`). Every approach tried goes here,
**especially the ones that failed or were dropped**, so they can be revisited:
a failed approach is often right under different conditions (filesystem, OS,
core count, workspace size), or works as one half of a hybrid.

Entry format:

```markdown
## <short name of the approach> (<YYYY-MM-DD>, branch `dev/...`, <status>)

Status: adopted | partial | failed | abandoned | superseded by <...>

- **Idea:** what was tried and why it should help.
- **Where:** files / functions touched; commit(s) if kept on a branch.
- **Result:** numbers (fork/bench scenario + step, before → after: wall, CPU,
  written, disk, lock waits), tests passed/failed, platforms checked.
- **Why it failed / what limits it:** root cause, not just the symptom.
- **Conditions where it might work:** e.g. "only on CoW filesystems", "only when
  > 8 cores", "if rustc gained X", "as the fallback for Y".
- **Revisit when:** what would make this worth trying again.
```
