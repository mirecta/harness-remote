<!-- harnessr:start -->
## harnessr (shared tasks and memory)

This repo is harnessr project `harness-remote` (see `.harnessr`). Tasks, progress, decisions and memory live in the
`harnessr` MCP server and are shared by all machines and agents — use it, not local notes.

- Start of a session: `get_context("harness-remote")`; follow its memory and the last handoff.
- "zober si ďalší task" → `claim_next`; "pracuj na #12" → `claim_task`. Work only on claimed tasks.
- While working: `post_progress`, check acceptance criteria, `link_commit`. UI/graphics work: upload screenshots
  (`ssh server harnessr upload --task <id> --name shot.png < shot.png`) before `finish_task`.
- Unsure about a product/design decision → `ask_question`, don't guess. Lasting decisions → `add_memory`.
- Leaving → `write_handoff`. Don't reorder the To do column unless asked.
- Human shortcuts: `/hssr-next`, `/hssr-task 12`, `/hssr-done`, `/hssr-board`, `/hssr-handoff`, `/hssr-note …`, `/hssr-join`.
<!-- harnessr:end -->
