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
await cc.create_scheduled_task({ name, prompt, cron_expression, timezone, run_at, delivery_channel, enabled, harness, model, reasoning });
await cc.update_scheduled_task({ task_id, name, prompt, cron_expression, timezone, run_at, delivery_channel, enabled, harness, model, reasoning });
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

- Schedules are optional five-field cron expressions. Omit `cron_expression` for an ad-hoc task triggered with `run_scheduled_task`; pass `cron_expression: ""` to `update_scheduled_task` to clear a schedule.
- A schedule is read in the task's `timezone`, an IANA name such as `America/New_York`. Pass the user's timezone when they state one or it is known from the conversation; when it is not, ask rather than guess. Omitted, the task uses Pacific Time, so say so in your reply.
- Runs must be at least an hour apart, and an owner (a person or a channel) can hold at most 10 tasks with a schedule. Manual tasks do not count. If a write is refused for either reason, tell the user which rule it broke; do not retry with a different schedule they did not ask for.

## One-off reminders

For something that should happen once ("remind me in 10 minutes", "check the build at 3pm"), create a task with no `cron_expression` and a `run_at`: an ISO 8601 time with an offset, such as `2026-01-05T15:00:00-05:00`, at most 7 days ahead. Work the time out from the current time and the user's timezone. The task runs once at that time and is a manual task afterwards; delete it then if the user will not want it again. A reminder needs no confirmation step: create it enabled and tell the user when it will run. To cancel one before it runs, pass `run_at: ""` to `update_scheduled_task` or delete the task. A task cannot have both a schedule and a `run_at`.

## Confirm before a schedule starts

A task with a schedule starts in two steps, so the user sees when it will run before it does:

1. Create it with `enabled: false`. The result's `upcoming_runs` lists its next runs in UTC even while it is disabled.
2. Tell the user the schedule, the destination and the next runs in their timezone, and ask them to confirm.
3. When they confirm, call `update_scheduled_task({ task_id, enabled: true })`. If they decline, delete the task.

Skip the confirmation only when the user's message already states the exact schedule and says to start it without asking. A manual task has no schedule to confirm; create it enabled.
- Encode recurrence only in the cron expression. Strip cadence phrases like "Each Monday" from the prompt, but keep time windows that affect the work, such as "messages from the past week".
- Write the prompt so it stands alone: the task runs in a fresh session without this conversation's context.

## After a change

Report the task ID, schedule, timezone, destination, enabled state, and next run. Do not repeat a successful mutation; if a call's outcome is unclear, check with `scheduled_tasks` or `scheduled_task` before retrying.
