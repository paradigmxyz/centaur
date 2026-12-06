import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

export interface SlackAppValues {
  slackAppId: string;
  slackBotUserId: string;
  slackBotToken: string;
  slackSigningSecret: string;
}

export function SlackAppFields({
  idPrefix,
  values,
  hasSaved = false,
  onChange,
}: {
  idPrefix: string;
  values: SlackAppValues;
  hasSaved?: boolean;
  onChange: (patch: Partial<SlackAppValues>) => void;
}) {
  return (
    <div className="grid gap-4 sm:grid-cols-2">
      <div className="space-y-1.5">
        <Label htmlFor={`${idPrefix}-app-id`}>Slack App ID</Label>
        <Input
          id={`${idPrefix}-app-id`}
          required
          className="font-mono"
          placeholder="A0123456789"
          value={values.slackAppId}
          onChange={(e) => onChange({ slackAppId: e.target.value })}
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor={`${idPrefix}-user-id`}>Slack Bot User ID</Label>
        <Input
          id={`${idPrefix}-user-id`}
          required
          className="font-mono"
          placeholder="U0123456789"
          value={values.slackBotUserId}
          onChange={(e) => onChange({ slackBotUserId: e.target.value })}
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor={`${idPrefix}-token`}>Bot User OAuth Token</Label>
        <Input
          id={`${idPrefix}-token`}
          type="password"
          required={!hasSaved}
          placeholder={hasSaved ? "•••••••• (saved, paste to rotate)" : "xoxb-..."}
          value={values.slackBotToken}
          onChange={(e) => onChange({ slackBotToken: e.target.value })}
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor={`${idPrefix}-secret`}>Signing Secret</Label>
        <Input
          id={`${idPrefix}-secret`}
          type="password"
          required={!hasSaved}
          placeholder={hasSaved ? "•••••••• (saved, paste to rotate)" : "Signing secret"}
          value={values.slackSigningSecret}
          onChange={(e) => onChange({ slackSigningSecret: e.target.value })}
        />
      </div>
    </div>
  );
}

interface RoleOption {
  id: string;
  name: string | null;
  foreign_id: string | null;
}

export function AccessModeFields({
  radioName,
  accessMode,
  onAccessModeChange,
  roles,
  selectedRoleIds,
  onToggleRole,
  emptyRolesMessage = "No roles configured.",
}: {
  radioName: string;
  accessMode: "everyone" | "roles";
  onAccessModeChange: (mode: "everyone" | "roles") => void;
  roles: RoleOption[];
  selectedRoleIds: string[];
  onToggleRole: (roleId: string) => void;
  emptyRolesMessage?: string;
}) {
  return (
    <div className="space-y-2">
      <div className="flex gap-4">
        <label className="flex items-center gap-2 text-sm">
          <input
            type="radio"
            name={radioName}
            checked={accessMode === "everyone"}
            onChange={() => onAccessModeChange("everyone")}
          />
          Everyone in Slack
        </label>
        <label className="flex items-center gap-2 text-sm">
          <input
            type="radio"
            name={radioName}
            checked={accessMode === "roles"}
            onChange={() => onAccessModeChange("roles")}
          />
          Principals with specific roles
        </label>
      </div>
      {accessMode === "roles" && (
        <div className="space-y-2 rounded-md border p-3">
          {roles.length === 0 ? (
            <p className="text-xs text-muted-foreground">{emptyRolesMessage}</p>
          ) : (
            roles.map((role) => (
              <label key={role.id} className="flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  checked={selectedRoleIds.includes(role.id)}
                  onChange={() => onToggleRole(role.id)}
                />
                <span>{role.name || role.foreign_id || role.id}</span>
                {role.foreign_id && (
                  <span className="font-mono text-xs text-muted-foreground">({role.foreign_id})</span>
                )}
              </label>
            ))
          )}
        </div>
      )}
    </div>
  );
}
