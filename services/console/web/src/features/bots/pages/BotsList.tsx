import { Link } from "react-router";

import { ErrorAlert } from "@/components/alerts";
import { ControlTabs } from "@/components/control-tabs";
import { DataTable, type Column } from "@/components/data-table";
import { PageHeader } from "@/components/page-header";
import { useSession } from "@/app/session";
import { RequireAccess } from "@/components/require-access";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { errorMessage } from "@/lib/api";

import { useBotList, type Bot } from "../api";

const linkClass = "text-primary hover:underline";

const columns: Column<Bot>[] = [
  {
    id: "name",
    header: "Bot",
    className: "whitespace-nowrap",
    cell: (bot) => (
      <div>
        <Link to={`/console/bots/${bot.id}`} className={`font-medium ${linkClass}`}>
          {bot.name}
        </Link>
        <div className="mt-0.5 font-mono text-xs text-muted-foreground">@{bot.slug}</div>
      </div>
    ),
  },
  {
    id: "principal",
    header: "Principal",
    className: "font-mono text-[13px] whitespace-nowrap",
    cell: (bot) =>
      bot.principal_id ? (
        <Link to={`/console/principals/${bot.principal_id}`} className={linkClass}>
          {bot.principal_foreign_id}
        </Link>
      ) : (
        <span className="font-sans text-xs text-muted-foreground">Inherits caller</span>
      ),
  },
  {
    id: "model",
    header: "Model",
    className: "whitespace-nowrap",
    cell: (bot) =>
      bot.model || bot.thinking_level ? (
        <div className="flex items-center gap-1.5">
          {bot.model && <span className="font-mono text-xs">{bot.model}</span>}
          {bot.thinking_level && (
            <Badge variant="outline" className="font-mono text-[11px]">
              {bot.thinking_level}
            </Badge>
          )}
        </div>
      ) : (
        <span className="text-xs text-muted-foreground">Default</span>
      ),
  },
  {
    id: "access",
    header: "Invokable by",
    cell: (bot) =>
      !bot.slack_app_id ? (
        <span className="text-xs text-muted-foreground">Via principal default</span>
      ) : bot.access_mode === "everyone" ? (
        <Badge variant="secondary">Everyone</Badge>
      ) : bot.allowed_roles.length > 0 ? (
        <div className="flex flex-wrap gap-1">
          {bot.allowed_roles.map((role) => (
            <Badge key={role.id} variant="outline">
              {role.name || role.foreign_id || role.id}
            </Badge>
          ))}
        </div>
      ) : (
        <span className="text-xs text-muted-foreground">No roles selected</span>
      ),
  },
  {
    id: "slack",
    header: "Slack App",
    className: "font-mono text-xs whitespace-nowrap",
    cell: (bot) =>
      bot.slack_app_id ? (
        <div>
          <div>{bot.slack_app_id}</div>
          <div className="text-muted-foreground">{bot.slack_bot_user_id}</div>
        </div>
      ) : (
        <span className="font-sans text-xs text-muted-foreground">None</span>
      ),
  },
  {
    id: "status",
    header: "Status",
    className: "whitespace-nowrap",
    cell: (bot) =>
      bot.enabled ? (
        <Badge variant="outline">Enabled</Badge>
      ) : (
        <Badge variant="secondary">Disabled</Badge>
      ),
  },
  {
    id: "open",
    header: <span className="sr-only">Open</span>,
    className: "w-12 text-right",
    cell: (bot) => (
      <Link
        to={`/console/bots/${bot.id}`}
        aria-label={`Open ${bot.name}`}
        className="text-muted-foreground hover:text-primary"
      >
        →
      </Link>
    ),
  },
];

export default function BotsListPage() {
  return (
    <RequireAccess allowed={(me) => me.user.status === "active"}>
      <BotsList />
    </RequireAccess>
  );
}

function BotsList() {
  const me = useSession();
  const list = useBotList();
  const bots = list.data ?? [];

  return (
    <div className="space-y-6">
      {me.acting_admin && <ControlTabs />}
      <PageHeader
        title="Bots"
        subtitle="Reusable nanocode prompts, models, and thinking levels — assign as a principal's default or connect a dedicated Slack app identity."
        actions={
          me.acting_admin ? (
            <Button asChild>
              <Link to="/console/bots/new">New bot</Link>
            </Button>
          ) : undefined
        }
      />

      {list.isError && <ErrorAlert>{errorMessage(list.error)}</ErrorAlert>}

      <DataTable
        columns={columns}
        rows={bots}
        rowKey={(bot) => bot.id}
        loading={list.isLoading}
        empty="No bots configured yet. Create a bot to connect an additional Slack identity."
      />
    </div>
  );
}
