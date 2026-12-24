import { zodResolver } from "@hookform/resolvers/zod";
import { useState } from "react";
import { Controller, useForm, useWatch } from "react-hook-form";
import { Link } from "react-router";
import { z } from "zod";

import { ErrorAlert } from "@/components/alerts";
import { CheckboxField, SelectField, TextareaField, TextField } from "@/components/form/fields";
import { applyApiErrors } from "@/components/form/form-errors";
import { SlackChannelPicker } from "@/components/slack-channel-picker";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { ApiError, errorMessage, humanize } from "@/lib/api";
import { cn } from "@/lib/utils";

import {
  deliveryChannelLoader,
  type HarnessType,
  type ReasoningLevel,
  type ScheduledTask,
  type ScheduledTaskInput,
  type SchedulePreset,
} from "../api";

export const SCHEDULE_PRESET_OPTIONS: { value: SchedulePreset; label: string }[] = [
  { value: "manual", label: "Manual only" },
  { value: "once", label: "Once" },
  { value: "daily", label: "Every day" },
  { value: "weekdays", label: "Every weekday" },
  { value: "mondays", label: "Mondays" },
  { value: "fridays", label: "Fridays" },
  { value: "custom", label: "Custom" },
];

// Select items cannot be empty, so the form keeps "default" for "no override".
const DEFAULT_SELECT = "default";
const HARNESS_TYPES: HarnessType[] = ["codex", "claudecode", "amp", "nanocode", "hermes", "pi", "omp"];
const HARNESS_LABELS: Record<HarnessType, string> = {
  codex: "Codex",
  claudecode: "Claude Code",
  amp: "Amp",
  nanocode: "Nanocode",
  hermes: "Hermes",
  pi: "Pi",
  omp: "OMP",
};
export const HARNESS_OPTIONS: { value: HarnessType | typeof DEFAULT_SELECT; label: string }[] = [
  { value: DEFAULT_SELECT, label: "Default" },
  ...HARNESS_TYPES.map((harness) => ({ value: harness, label: HARNESS_LABELS[harness] })),
];

const REASONING_LEVELS: ReasoningLevel[] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
export const REASONING_OPTIONS: { value: ReasoningLevel | typeof DEFAULT_SELECT; label: string }[] = [
  { value: DEFAULT_SELECT, label: "Default" },
  ...REASONING_LEVELS.map((level) => ({ value: level, label: level })),
];

// Cron weekday values, Sunday last.
export const CUSTOM_DAYS: [string, string][] = [
  ["Mon", "1"],
  ["Tue", "2"],
  ["Wed", "3"],
  ["Thu", "4"],
  ["Fri", "5"],
  ["Sat", "6"],
  ["Sun", "0"],
];

// A delivery destination typed by hand must be a channel (the DM is its own mode).
const CHANNEL_ID_PATTERN = /^[CDG][A-Z0-9]{8,}$/;
const FIELDS = ["name", "prompt", "delivery_channel", "run_at", "harness", "model", "reasoning"] as const;
// Mirrors the server, which accepts the model ID shape Slack's --model flag does.
const MODEL_PATTERN = /^[A-Za-z0-9][A-Za-z0-9._/-]*$/;

function toDateTimeLocalValue(iso: string | null): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function fromDateTimeLocalValue(local: string): string | null {
  const trimmed = local.trim();
  if (!trimmed) return null;
  const date = new Date(trimmed);
  if (Number.isNaN(date.getTime())) return null;
  return date.toISOString();
}

function buildSchema(initialRunAt: string) {
  return z
    .object({
      name: z.string().trim().min(1, "can't be blank").max(100, "is too long (maximum is 100 characters)"),
      prompt: z.string().trim().min(1, "can't be blank"),
      delivery_mode: z.enum(["dm", "channel"]),
      delivery_channel: z.string(),
      schedule_preset: z.enum(["manual", "once", "daily", "weekdays", "mondays", "fridays", "custom"]),
      run_at: z.string(),
      custom_days: z.array(z.string()),
      custom_time: z.string(),
      enabled: z.boolean(),
      harness: z.enum([DEFAULT_SELECT, ...HARNESS_TYPES]),
      model: z
        .string()
        .trim()
        .refine(
          (model) => model === "" || MODEL_PATTERN.test(model),
          "must be one model ID without spaces or a leading -",
        ),
      reasoning: z.enum([DEFAULT_SELECT, ...REASONING_LEVELS]),
    })
    // Rules the API would otherwise only report as a generic cron/channel error.
    .superRefine((values, ctx) => {
      if (values.delivery_mode === "channel" && values.delivery_channel.trim() === "") {
        ctx.addIssue({ code: "custom", path: ["delivery_channel"], message: "Choose a Slack channel." });
      }
      if (values.schedule_preset === "once") {
        if (values.run_at.trim() === "") {
          ctx.addIssue({ code: "custom", path: ["run_at"], message: "can't be blank" });
        } else {
          const parsed = new Date(values.run_at);
          if (Number.isNaN(parsed.getTime())) {
            ctx.addIssue({ code: "custom", path: ["run_at"], message: "must be a valid date and time" });
          } else if (values.run_at !== initialRunAt && parsed.getTime() <= Date.now()) {
            ctx.addIssue({ code: "custom", path: ["run_at"], message: "must be in the future" });
          }
        }
      }
      if (values.schedule_preset === "custom") {
        if (values.custom_days.length === 0) {
          ctx.addIssue({ code: "custom", path: ["custom_days"], message: "Choose at least one day." });
        }
        if (values.custom_time === "") {
          ctx.addIssue({ code: "custom", path: ["custom_time"], message: "can't be blank" });
        }
      }
    });
}

type Values = z.infer<ReturnType<typeof buildSchema>>;

interface ScheduledTaskFormProps {
  task: ScheduledTask;
  submitLabel: string;
  onSubmit: (data: ScheduledTaskInput) => Promise<unknown>;
}

export function ScheduledTaskForm({ task, submitLabel, onSubmit }: ScheduledTaskFormProps) {
  const dmUserId = task.direct_message_user_id;
  const initialRunAt = toDateTimeLocalValue(task.run_at);
  const form = useForm<Values>({
    resolver: zodResolver(buildSchema(initialRunAt)),
    defaultValues: {
      name: task.name ?? "",
      prompt: task.prompt ?? "",
      delivery_mode: task.delivery_mode === "dm" && !dmUserId ? "channel" : task.delivery_mode,
      delivery_channel: task.delivery_mode === "channel" ? (task.delivery_channel ?? "") : "",
      schedule_preset: task.schedule_preset,
      run_at: initialRunAt,
      custom_days: task.custom_days,
      custom_time: task.custom_time,
      enabled: task.enabled,
      harness: task.harness ?? DEFAULT_SELECT,
      model: task.model ?? "",
      reasoning: task.reasoning ?? DEFAULT_SELECT,
    },
  });
  const [channelValid, setChannelValid] = useState(true);
  const [saveError, setSaveError] = useState<unknown>(null);
  const deliveryMode = useWatch({ control: form.control, name: "delivery_mode" });
  const schedulePreset = useWatch({ control: form.control, name: "schedule_preset" });
  const loadOptions = deliveryChannelLoader(task.id);

  const submit = form.handleSubmit(async (values) => {
    setSaveError(null);
    try {
      await onSubmit({
        ...values,
        delivery_channel: values.delivery_mode === "channel" ? values.delivery_channel : "",
        run_at:
          values.schedule_preset === "once"
            ? values.run_at === initialRunAt && task.run_at
              ? task.run_at
              : fromDateTimeLocalValue(values.run_at)
            : null,
        custom_days: values.schedule_preset === "custom" ? values.custom_days : [],
        harness: values.harness === DEFAULT_SELECT ? "" : values.harness,
        reasoning: values.reasoning === DEFAULT_SELECT ? "" : values.reasoning,
      });
    } catch (error) {
      setSaveError(error);
      applyApiErrors(form.setError, error, FIELDS);
    }
  });

  const messages = saveErrorMessages(saveError);
  const cronError = saveError instanceof ApiError && (saveError.fieldErrors.cron_expression?.length ?? 0) > 0;
  const customTimeError = form.formState.errors.custom_time;
  const runAtError = form.formState.errors.run_at;
  const oneShotCompleted = Boolean(task.run_at && !task.next_run_at && task.last_run_at);

  return (
    <form onSubmit={submit} className="max-w-3xl space-y-6 rounded-xl border bg-card p-6 shadow-xs" noValidate>
      {messages.length > 0 && (
        <ErrorAlert className="mb-0">
          <p className="font-semibold">Could not save this task:</p>
          <ul className="mt-2 list-disc space-y-1 pl-5">
            {messages.map((message) => (
              <li key={message}>{message}</li>
            ))}
          </ul>
        </ErrorAlert>
      )}

      <TextField
        control={form.control}
        name="name"
        label="Name"
        placeholder="Daily support summary"
        hint="A label for finding and managing this task in the console."
      />

      <TextareaField
        control={form.control}
        name="prompt"
        label="Agent prompt"
        rows={12}
        placeholder="Review open support issues and summarize the most important changes."
        hint="Each run sends this prompt through one agent turn."
      />

      <fieldset>
        <legend className="mb-3 block text-sm font-medium">Deliver to</legend>
        <Controller
          control={form.control}
          name="delivery_mode"
          render={({ field }) => (
            <RadioGroup
              name={field.name}
              value={field.value}
              onValueChange={(next) => field.onChange(next)}
              className="flex flex-wrap gap-x-6 gap-y-3"
            >
              <label className={cn("flex items-center gap-2 text-sm", dmUserId ? "cursor-pointer" : "cursor-not-allowed opacity-60")}>
                <RadioGroupItem value="dm" disabled={!dmUserId} />
                <span>Deliver to my DM</span>
              </label>
              <label className="flex cursor-pointer items-center gap-2 text-sm">
                <RadioGroupItem value="channel" />
                <span>Deliver to a channel</span>
              </label>
            </RadioGroup>
          )}
        />
        {deliveryMode === "channel" && (
          <div className="mt-3">
            <Controller
              control={form.control}
              name="delivery_channel"
              render={({ field, fieldState }) => (
                <>
                  <SlackChannelPicker
                    aria-label="Delivery channel"
                    loadOptions={loadOptions}
                    value={field.value}
                    selectedLabel={
                      task.delivery_mode === "channel" && field.value === task.delivery_channel ? task.delivery_name : null
                    }
                    onChange={field.onChange}
                    onValidityChange={setChannelValid}
                    pattern={CHANNEL_ID_PATTERN}
                  />
                  {fieldState.error && (
                    <p className="mt-1.5 text-xs text-destructive">{fieldState.error.message}</p>
                  )}
                </>
              )}
            />
            <p className="text-xs text-muted-foreground">
              Public channels are always available. Private channels require both you and the Centaur bot to be members.
            </p>
          </div>
        )}
        {!dmUserId && (
          <p className="mt-2 text-xs text-muted-foreground">
            Connect your Slack account to deliver to your DM.
          </p>
        )}
      </fieldset>

      <div>
        <SelectField
          control={form.control}
          name="schedule_preset"
          label="Schedule"
          options={SCHEDULE_PRESET_OPTIONS}
          hint="Choose Manual only for an ad-hoc task, Once for a single future run, or a preset at 9:00 AM Pacific Time."
        />

        {schedulePreset === "once" && (
          <fieldset className="mt-4 rounded-lg border bg-muted/30 p-4">
            <legend className="px-1 text-sm font-semibold">One-time schedule</legend>
            <div className="max-w-xs">
              <label htmlFor="scheduled-task-run-at" className="mb-2 block text-sm font-medium">
                Run at
              </label>
              <Input
                id="scheduled-task-run-at"
                type="datetime-local"
                required
                aria-invalid={runAtError ? true : undefined}
                {...form.register("run_at")}
              />
              {runAtError && (
                <p className="mt-1.5 text-xs text-destructive">{runAtError.message}</p>
              )}
              <p className="mt-2 text-xs text-muted-foreground">
                {oneShotCompleted
                  ? "This one-time task has already run. Choose a new future time to schedule it again."
                  : "Runs once at this time in your local timezone, then will not run again."}
              </p>
            </div>
          </fieldset>
        )}

        {schedulePreset === "custom" && (
          <fieldset className="mt-4 rounded-lg border bg-muted/30 p-4">
            <legend className="px-1 text-sm font-semibold">Custom schedule</legend>
            <Controller
              control={form.control}
              name="custom_days"
              render={({ field, fieldState }) => (
                <div role="group" aria-labelledby="custom-days-label">
                  <span id="custom-days-label" className="mb-2 block text-sm font-medium">
                    Days
                  </span>
                  <div className="grid grid-cols-4 gap-2 sm:grid-cols-7">
                    {CUSTOM_DAYS.map(([label, value]) => (
                      <label
                        key={value}
                        className="flex cursor-pointer items-center justify-center gap-2 rounded-lg border bg-background px-2 py-2 text-sm transition-colors hover:bg-accent has-data-[state=checked]:border-primary/50 has-data-[state=checked]:bg-primary/10 dark:bg-input/30"
                      >
                        <Checkbox
                          value={value}
                          checked={field.value.includes(value)}
                          onCheckedChange={(checked) =>
                            field.onChange(
                              checked === true
                                ? [...field.value, value]
                                : field.value.filter((day) => day !== value),
                            )
                          }
                        />
                        <span>{label}</span>
                      </label>
                    ))}
                  </div>
                  {fieldState.error && (
                    <p className="mt-1.5 text-xs text-destructive">{fieldState.error.message}</p>
                  )}
                </div>
              )}
            />
            <div className="mt-4 max-w-xs">
              <label htmlFor="scheduled-task-custom-time" className="mb-2 block text-sm font-medium">
                Time
              </label>
              <Input
                id="scheduled-task-custom-time"
                type="time"
                required
                aria-invalid={customTimeError ? true : undefined}
                {...form.register("custom_time")}
              />
              {customTimeError && (
                <p className="mt-1.5 text-xs text-destructive">{customTimeError.message}</p>
              )}
              <p className="mt-2 text-xs text-muted-foreground">Custom schedules use Pacific Time.</p>
            </div>
          </fieldset>
        )}
        {cronError && (
          <p className="mt-2 text-xs text-destructive">Choose at least one day and a time.</p>
        )}
      </div>

      <fieldset className="grid gap-4 sm:grid-cols-3">
        <legend className="mb-3 block text-sm font-medium">Agent</legend>
        <SelectField
          control={form.control}
          name="harness"
          label="Harness"
          options={HARNESS_OPTIONS}
          hint="Leave on Default to use the deployment's default harness."
        />
        <TextField
          control={form.control}
          name="model"
          label="Model"
          placeholder="Harness default"
          hint="A model ID the selected harness serves. Runs with a model it doesn't serve fail. Leave blank for the default."
        />
        <SelectField
          control={form.control}
          name="reasoning"
          label="Reasoning"
          options={REASONING_OPTIONS}
          hint="Some harnesses fail a run on a level the model doesn't support; Amp and Nanocode ignore it."
        />
      </fieldset>

      <div className="rounded-lg border bg-muted/30 px-4 py-3">
        <CheckboxField
          control={form.control}
          name="enabled"
          label="Task enabled"
          hint="Disabled tasks remain saved but cannot run."
        />
      </div>

      <div className="flex flex-wrap items-center gap-3">
        <Button
          type="submit"
          disabled={form.formState.isSubmitting || (deliveryMode === "channel" && !channelValid)}
        >
          {submitLabel}
        </Button>
        <Button asChild variant="secondary">
          <Link to="/console/scheduled_tasks">Cancel</Link>
        </Button>
      </div>
    </form>
  );
}

function saveErrorMessages(error: unknown): string[] {
  if (!error) return [];
  if (error instanceof ApiError && error.status === 422 && Object.keys(error.fieldErrors).length > 0) {
    return Object.entries(error.fieldErrors).flatMap(([key, list]) =>
      list.map((message) => (key === "base" ? message : `${humanize(key)} ${message}`)),
    );
  }
  return [errorMessage(error)];
}
