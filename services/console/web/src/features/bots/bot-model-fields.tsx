import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";

import { BOT_MODELS, BOT_THINKING_LEVELS, type BotThinkingLevel } from "./api";

const DEFAULT_OPTION = "__default__";

export function BotModelFields({
  idPrefix,
  model,
  thinkingLevel,
  onModelChange,
  onThinkingLevelChange,
}: {
  idPrefix: string;
  model: string | null;
  thinkingLevel: BotThinkingLevel | null;
  onModelChange: (model: string | null) => void;
  onThinkingLevelChange: (level: BotThinkingLevel | null) => void;
}) {
  const hasCustomModel =
    model !== null && !BOT_MODELS.some((option) => option.value === model);

  return (
    <div className="grid gap-4 sm:grid-cols-2">
      <div className="space-y-1.5">
        <Label htmlFor={`${idPrefix}-model`}>Pinned model</Label>
        <Select
          value={model ?? DEFAULT_OPTION}
          onValueChange={(value) => onModelChange(value === DEFAULT_OPTION ? null : value)}
        >
          <SelectTrigger id={`${idPrefix}-model`} className="w-full">
            <SelectValue placeholder="Default (brain default)" />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={DEFAULT_OPTION}>Default (brain default)</SelectItem>
            {hasCustomModel && (
              <SelectItem value={model}>
                <span className="font-mono">{model}</span>
              </SelectItem>
            )}
            {BOT_MODELS.map((option) => (
              <SelectItem key={option.value} value={option.value}>
                <span>{option.label}</span>
                <span className="font-mono text-xs text-muted-foreground">{option.value}</span>
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <p className="text-xs text-muted-foreground">
          Overrides caller model flags for new threads.
        </p>
      </div>
      <div className="space-y-1.5">
        <Label htmlFor={`${idPrefix}-thinking`}>Pinned thinking level</Label>
        <Select
          value={thinkingLevel ?? DEFAULT_OPTION}
          onValueChange={(value) =>
            onThinkingLevelChange(
              value === DEFAULT_OPTION ? null : (value as BotThinkingLevel),
            )
          }
        >
          <SelectTrigger id={`${idPrefix}-thinking`} className="w-full">
            <SelectValue placeholder="Default (brain default)" />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={DEFAULT_OPTION}>Default (brain default)</SelectItem>
            {BOT_THINKING_LEVELS.map((level) => (
              <SelectItem key={level.value} value={level.value}>
                {level.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <p className="text-xs text-muted-foreground">
          Overrides caller thinking level for new threads.
        </p>
      </div>
    </div>
  );
}
