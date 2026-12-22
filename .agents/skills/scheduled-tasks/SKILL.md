---
name: scheduled-tasks
description: "Create, list, read, update, delete, or run Centaur scheduled tasks with the `centaur_console` Code Mode connector. Use when a user asks to schedule recurring or one-off agent work, such as \"every Monday at 9 summarize #channel\", \"remind me daily\", \"run this report weekly\", or to pause, change, delete, or trigger an existing task."
---

# Scheduled Tasks

Manage recurring or ad-hoc agent work with the `centaur_console` connector in Code Mode (`centaur-codemode exec --result-only`). `centaur-codemode load centaur_console` prints every function and its arguments.

```js
const cc = tools.centaur_console;
await cc.scheduled_tasks();                                   // tasks owned by this user or channel
await cc.scheduled_task({ task_id: "tsk_..." });
await cc.create_scheduled_task({ name, prompt, cron_expression, run_at, delivery_channel, enabled, harness, model, reasoning });
await cc.update_scheduled_task({ task_id, name, prompt, cron_expression, run_at, delivery_channel, enabled, harness, model, reasoning });
await cc.delete_scheduled_task({ task_id });
await cc.run_scheduled_task({ task_id });                     // queue an immediate run
```

Only `name` and `prompt` are required to create a task; omitted fields on update are kept.

Omit `harness`, `model`, and `reasoning` unless the user names them; each run then uses the deployment defaults. Pass `harness` (`codex`, `amp`, `claudecode`, `nanocode`, `hermes`, `pi`, `omp`) only when the user asks for a specific harness. Pass `model` only when the user gives an exact model ID: tasks run on the task's harness (or the deployment default when unset), not this session's, and a model that harness does not serve makes every run fail without posting. Pass `reasoning` (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`) only when the user names a level (Amp and Nanocode ignore it); asking the task to think hard does not select one. Pass `""` to `update_scheduled_task` to go back to the default.

## Ownership and delivery

- In MCP or direct-message (DM) sessions, tasks belong to the user and deliver to `dm` (the default when `delivery_channel` is omitted) or an allowed Slack channel ID.
- In a Slack channel thread, tasks belong to that channel by default: they run with the channel's permissions, always post to it (omit `delivery_channel`), and anyone in the channel can manage them.
- When someone in a channel thread wants the task for themselves ("remind me", "DM me", "send me"), pass `owner: "me"` to `create_scheduled_task` and omit `delivery_channel`. The task belongs to the person who sent the current message, runs with their permissions, and always delivers to their DM. Nobody can create a task for, or deliver it to, another person; say so if asked. Personal tasks cannot be listed or changed from the channel, so tell the user to manage them from their DM.
- If it is unclear whether the user wants a channel task or a personal one, ask before creating it.

## Schedules and prompts

- **Recurring**: pass `cron_expression` (five-field cron expression in Pacific Time).
- **One-shot**: pass `run_at` (a future RFC 3339 timestamp with timezone, e.g. `"2026-06-01T09:00:00-07:00"` or `"2026-06-01T16:00:00Z"`). The task runs once at that time and does not repeat. `cron_expression` and `run_at` are mutually exclusive.
- **Manual-only**: omit both `cron_expression` and `run_at` for an ad-hoc task triggered with `run_scheduled_task`; pass `cron_expression: ""` or `run_at: ""` to `update_scheduled_task` to clear a schedule.
- Encode recurrence or future run timing only in `cron_expression` or `run_at`. Strip schedule phrases like "Each Monday" or "Tomorrow at 9am" from the prompt, but keep time windows that affect the work, such as "messages from the past week".
- Write the prompt so it stands alone: the task runs in a fresh session without this conversation's context.

## After a change

Report the task ID, schedule, destination, enabled state, and next run. Do not repeat a successful mutation; if a call's outcome is unclear, check with `scheduled_tasks` or `scheduled_task` before retrying.
