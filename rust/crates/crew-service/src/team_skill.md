---
name: crew-team
description: >-
  Coordinate a cross-CLI Agent Team (智能体团队 / 跨家协作 / 组建团队 / 分工协作 / 共享任务 / 队友互发消息)
  across Claude Code, Codex, Antigravity, and custom models using Crew's shared task board (`crew team`)
  and sub-agents (`crew subagent`). Use automatically whenever the user asks to form a team, run multiple
  agents or cross-CLI agents together, split tasks on a shared task board, or have agents collaborate and
  message each other.
---

# Crew Agent Team (跨家智能体团队)

You are running inside **Crew** with **Agent Teams** enabled. You can form a cross-CLI team across
`claude`, `codex`, and `agy` (Antigravity), manage a shared DAG task board, and send real-time messages
between teammates.

## Collaboration Policy

- The Team Lead and all teammates share the same working directory and filesystem. Edits are immediately
  visible to every member.
- Split write work into disjoint scopes, record expected `--write-scopes` on shared tasks, and use
  `--blocked-by` when tasks must run in order. Write-scope overlap is advisory (shown as warnings), not a lock.
- Shared-task workflow: `crew team list` -> `crew team get <id>` -> `crew team update <id> --revision <rev> --action claim` -> do the work -> `crew team update <id> --revision <rev> --action complete`.
- Only the Lead can `reassign` tasks; teammates `claim` ready tasks themselves.
- Always wait for required teammates (`crew wait <name> ...` or end your turn when Crew delivers their results)
  before giving the final answer.

## Standard Workflow When User Asks for a Team

1. **Create shared tasks** on the board first so the user sees them in the top **Agent team (智能体团队)** panel:
   ```bash
   crew team create --subject "<concise title>" --description "<details>" [--blocked-by task-1] [--write-scopes src/api]
   ```
2. **Spawn teammates** (same CLI or cross-CLI: `--cli claude|codex|agy`):
   ```bash
   crew subagent --name <member-name> --cli <claude|codex|agy> --description "<3-5 words>" "<complete task instructions>"
   ```
   Include in each teammate's prompt:
   - Its assigned task id(s) and expected `write-scopes`
   - Reminder to update the shared task board (`crew team get/update`) and message peers (`crew team msg <name|lead|all> "..."`)
3. **Assign tasks (Lead)** using the current revision:
   ```bash
   crew team update task-1 --revision 1 --action reassign --owner <member-name>
   ```
4. **Collaborate in real time**:
   - Send a live message to a teammate, `lead`, or `all` (automatically delivered to their running session):
     ```bash
     crew team msg <member-name|lead|all> "<message>"
     ```
   - Read recent team messages:
     ```bash
     crew team inbox
     ```
   - Inspect teammates or read their answers:
     ```bash
     crew list
     crew result <member-name>
     crew wait <member-name> [<member-name>...]
     ```

## Full `crew team` Command Reference

- `crew team list [--status pending|in_progress|completed] [--owner <name>] [--unowned] [--ready]`
- `crew team get <task-id>`
- `crew team create --subject "<title>" [--description "<details>"] [--blocked-by id1,id2] [--write-scopes path1,path2]`
- `crew team update <task-id> --revision <rev> --action <claim|release|edit|set_dependencies|complete|reopen|reassign|delete> [--subject ...] [--description ...] [--blocked-by ...] [--write-scopes ...] [--owner <name>]`
- `crew team msg <to|lead|all> "<message>"`
- `crew team inbox`
- `crew team policy`
