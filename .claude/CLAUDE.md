# Project Tooling

This project has three Claude Code integrations installed. Their hooks/plugins already do the actual enforcement — this file documents the intended workflow so plans, answers, and searches stay consistent with it. On top of those sits the **agentic harness** (agents, commands, skill routing) described below.

## Agentic harness

Full structure & usage: `.claude/HARNESS.md` · Discovered-skill report: `.claude/SKILL_INVENTORY.md` · Self-check: `bash .claude/harness/validate.sh`

### Commands

- `/verify [--full|--rust|--frontend]` — staged evidence gate (typecheck/lint/unit → risk-register gate → Rust → e2e). Never claim done without its output.
- `/review [ref|--staged]` — parallel multi-axis review: dispatches `rust-core-reviewer` / `react-ui-reviewer` / `security-auditor` on the diff, reports findings only.
- `/debug <symptom>` — systematic root-cause loop; no edits until the cause is confirmed.
- `/release-preflight` — GO/NO-GO: runs exactly the gates `release.yml` runs.

### Agents (`.claude/agents/`)

- `rust-core-reviewer` — `src-tauri/`: data-integrity, async safety, IPC contract drift.
- `react-ui-reviewer` — `src/`: hooks/state, render perf, a11y, conventions.
- `security-auditor` — privacy invariants: zero cloud data path, Keychain-only secrets, SQLCipher, sanitized HTML, no PII in logs.

### Skill routing (global skills — auto-discovered from `~/.claude/skills`, never copied into this repo)

| When this comes up | Use |
| --- | --- |
| Any new feature / behavior change (before code) | `brainstorming` |
| Multi-step task with a spec | `planning-and-task-breakdown` → `writing-plans` |
| Executing a written plan inline | `executing-plans` |
| New logic or bugfix (test-first) | `tdd` |
| Change touching more than one file | `incremental-implementation` |
| Any bug, test failure, or surprise | `systematic-debugging` (or `/debug`) |
| Before claiming work is complete | `verification-before-completion` (or `/verify`) |
| Reviewing a diff or PR | `code-review` + the three agents (or `/review`) |
| Committing, branching, merging, releasing a branch | `git-workflow-and-versioning`, `finishing-a-development-branch` |
| Auth, DB, ingestion, licensing, logging changes | `security-and-hardening` + `security-auditor` |
| React component / rendering work | `vercel-react-best-practices` |
| Forms, dialogs, modals, toasts, axe findings | `accessibility-engineering` |
| Performance work | `performance-optimization` |
| Adding logs/metrics/diagnostic evidence | `observability-and-instrumentation` |
| Tauri command / event payload design | `api-and-interface-design` |
| `.github/workflows/` changes | `ci-cd-and-automation` |
| Docs, ADRs, stale-documentation checks | `documentation-and-adrs` |
| Cutting a release | `shipping-and-launch` (or `/release-preflight`) |
| Browser/E2E verification | `webapp-testing` |
| Editing CLAUDE.md or harness/skill docs | `writing-for-agents` |
| Not sure which skill applies | `using-agent-skills` |
| 2+ independent tasks in parallel | `dispatching-parallel-agents` |

All other discovered skills and their statuses: `.claude/SKILL_INVENTORY.md`.

## Codebase analysis — graphify

- Before reading raw source files to answer a structure/architecture/dependency question, run `graphify query <topic>` first and lead with that result instead of grepping cold.
- For broad questions ("how does X work", "what depends on Y", "where does this data flow"), check `graphify-out/GRAPH_REPORT.md` before exploring the repo manually.
- The knowledge graph refreshes itself via git hooks after each commit — you shouldn't normally need to run `graphify update` yourself. If a query looks stale relative to very recent uncommitted changes, say so rather than trusting it silently.

## Code style — ponytail

- Default to the most minimal implementation that satisfies the requirement. No speculative abstraction, no config options nobody asked for, no wrapper layers "for future flexibility."
- Before adding a new component, dependency, or utility, check whether something already in the codebase (or native language/stdlib) already covers it.
- Available commands: `/ponytail-review` (diff-level over-engineering check), `/ponytail-audit` (whole-repo audit), `/ponytail-debt` (harvest deferred shortcuts into a ledger), `/ponytail-gain` (impact report), `/ponytail-help`.

## Token/output compression — headroom

- Session traffic already routes through the local headroom proxy — no action needed for this to take effect.
- If a tool result looks compressed in a way that's missing detail you actually need, call `headroom_retrieve` to pull the original uncompressed content back rather than re-running the command or guessing.
