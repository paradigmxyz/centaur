import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

export type SlackConnectionMode = "webhook" | "socket";

export interface SlackAppValues {
  slackMode: SlackConnectionMode;
  slackAppId: string;
  slackBotUserId: string;
  slackBotToken: string;
  slackSigningSecret: string;
  slackAppToken: string;
}

export function SlackAppFields({
  idPrefix,
  values,
  hasSaved = false,
  savedMode = null,
  onChange,
}: {
  idPrefix: string;
  values: SlackAppValues;
  hasSaved?: boolean;
  savedMode?: SlackConnectionMode | null;
  onChange: (patch: Partial<SlackAppValues>) => void;
}) {
  const modeUnchanged = hasSaved && savedMode === values.slackMode;
  return (
    <div className="space-y-4">
      <div className="space-y-1.5">
        <Label>Connection Mode</Label>
        <div className="flex gap-4">
          <label className="flex items-center gap-2 text-sm">
            <input
              type="radio"
              name={`${idPrefix}-mode`}
              checked={values.slackMode === "webhook"}
              onChange={() => onChange({ slackMode: "webhook" })}
            />
            Webhook (HTTP)
          </label>
          <label className="flex items-center gap-2 text-sm">
            <input
              type="radio"
              name={`${idPrefix}-mode`}
              checked={values.slackMode === "socket"}
              onChange={() => onChange({ slackMode: "socket" })}
            />
            Socket Mode (WebSocket)
          </label>
        </div>
      </div>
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
        {values.slackMode === "socket" ? (
          <div className="space-y-1.5">
            <Label htmlFor={`${idPrefix}-app-token`}>App-Level Token</Label>
            <Input
              id={`${idPrefix}-app-token`}
              type="password"
              required={!modeUnchanged}
              placeholder={modeUnchanged ? "•••••••• (saved, paste to rotate)" : "xapp-..."}
              value={values.slackAppToken}
              onChange={(e) => onChange({ slackAppToken: e.target.value })}
            />
          </div>
        ) : (
          <div className="space-y-1.5">
            <Label htmlFor={`${idPrefix}-secret`}>Signing Secret</Label>
            <Input
              id={`${idPrefix}-secret`}
              type="password"
              required={!modeUnchanged}
              placeholder={modeUnchanged ? "•••••••• (saved, paste to rotate)" : "Signing secret"}
              value={values.slackSigningSecret}
              onChange={(e) => onChange({ slackSigningSecret: e.target.value })}
            />
          </div>
        )}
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

interface EditorUserOption {
  id: string;
  email: string;
  name: string | null;
  status: string;
  admin: boolean;
}

export function BotEditorsField({
  users,
  selectedEditorIds,
  onToggleEditor,
}: {
  users: EditorUserOption[];
  selectedEditorIds: string[];
  onToggleEditor: (userId: string) => void;
}) {
  const candidates = users.filter((u) => u.status === "active" && !u.admin);
  return (
    <div className="space-y-2 rounded-md border p-3">
      {candidates.length === 0 ? (
        <p className="text-xs text-muted-foreground">
          No active non-admin Console users found. Admins can always edit every bot.
        </p>
      ) : (
        candidates.map((user) => (
          <label key={user.id} className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              checked={selectedEditorIds.includes(user.id)}
              onChange={() => onToggleEditor(user.id)}
            />
            <span>{user.name || user.email}</span>
            {user.name && (
              <span className="font-mono text-xs text-muted-foreground">({user.email})</span>
            )}
          </label>
        ))
      )}
    </div>
  );
}
