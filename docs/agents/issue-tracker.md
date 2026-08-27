# Issue tracker: cliban

Work for this repo is tracked on the local cliban board, driven by the `cliban` CLI.
Every read takes `--json`. The command surface is specified by the `cliban` skill;
the workflow contract that governs where each artifact lands is the
`cliban-workflow` skill, which ships in the separate `cliban-flow` plugin.

- **Project key:** AYEAYE
- **Key policy:** everywhere (dispatcher branches and commits carry keys; source code, comments, tests, and docs do not)
- **Workspace convention:** dispatcher-managed worktree at `.worktrees/<git_branch_name>`
- **Reviewer:** none — general-purpose agent with the inline brief

## Where artifacts live

| Artifact | Home |
|---|---|
| Spec / PRD | issue `## Spec` |
| Implementation plan | issue `## Plan` — proportional and optionally structured for `lint`/`tick`/`promote` |
| Progress, findings, dead ends | issue `## Activity Log` via `cliban issue log` |
| Durable reusable lessons | project `## Notes` — search first: `cliban project search AYEAYE "<terms>" --json` |
| ADRs, CONTEXT.md, domain docs | this repo, plaintext, git-tracked — never cliban |

Implementation plans are deliberately not git-tracked. ADRs deliberately are.

## When a skill says "publish to the issue tracker"

```bash
cliban issue add "<title>" --project AYEAYE --label <bug|feature|refactor|chore> \
  --description-file - --json <<'EOF'
## Spec

<the spec>
EOF
```

## When a skill says "fetch the relevant ticket"

```bash
cliban issue show KEY --json                    # whole issue
cliban issue cat KEY --section spec|plan|activity|notes
cliban issue current --json                     # issue for the current branch
```

## Blocking edges

`--blocks` / `--blocked-by` on `issue add` / `issue edit`. Relations live on the
board — never as `Blocked by:` text lines in repo files.
