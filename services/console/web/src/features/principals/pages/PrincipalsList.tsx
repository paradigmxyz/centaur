import { ChevronDown, ListFilter, Search } from "lucide-react";
import { useMemo, useState, type FormEvent } from "react";
import { Link, useSearchParams } from "react-router";

import { ErrorAlert } from "@/components/alerts";
import { RolePill, ResourceBadge } from "@/components/badges";
import { ControlTabs } from "@/components/control-tabs";
import { DataTable, type Column } from "@/components/data-table";
import { LocalTime } from "@/components/local-time";
import { PageHeader } from "@/components/page-header";
import { usePageParam } from "@/components/pagination";
import { RequireAccess } from "@/components/require-access";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { errorMessage } from "@/lib/api";
import { displayLabel, pluralize, truncateMiddle } from "@/lib/format";
import { cn } from "@/lib/utils";

import { usePrincipalList, usePrincipalTotal, type Principal } from "../api";
import {
  PRINCIPAL_KIND_SLUGS,
  parseKindParams,
  principalKindLabel,
  type PrincipalKind,
} from "../principal-kinds";

const columns: Column<Principal>[] = [
  {
    id: "name",
    header: "Name",
    className: "w-[28%] overflow-hidden text-foreground",
    cell: (principal) => {
      const name = principal.name || "unnamed";
      return (
        <Link
          to={`/console/principals/${principal.id}`}
          title={name}
          className={cn(
            "block min-w-0 truncate text-primary hover:underline",
            !principal.name && "text-muted-foreground",
          )}
        >
          {truncateMiddle(name, 64)}
        </Link>
      );
    },
  },
  {
    id: "kind",
    header: "Kind",
    className: "w-[18%] overflow-hidden whitespace-nowrap",
    cell: (principal) => <ResourceBadge title={principal.kind}>{principal.kind.toUpperCase()}</ResourceBadge>,
  },
  {
    id: "roles",
    header: "Roles",
    className: "w-[28%] overflow-hidden",
    cell: (principal) =>
      principal.roles.length === 0 ? (
        <span className="text-muted-foreground">—</span>
      ) : (
        <div className="flex min-w-0 flex-wrap gap-1">
          {[...principal.roles]
            .sort((a, b) => displayLabel(a).localeCompare(displayLabel(b)))
            .map((role) => (
              <RolePill key={role.id} title={displayLabel(role)}>
                {truncateMiddle(displayLabel(role), 30)}
              </RolePill>
            ))}
        </div>
      ),
  },
  {
    id: "created",
    header: "Created",
    className: "w-[13%] whitespace-nowrap text-xs text-muted-foreground",
    cell: (principal) => <LocalTime value={principal.created_at} format="compact" />,
  },
  {
    id: "updated",
    header: "Updated",
    className: "w-[13%] whitespace-nowrap text-xs text-muted-foreground",
    cell: (principal) => <LocalTime value={principal.updated_at} format="compact" />,
  },
];

export default function PrincipalsListPage() {
  return (
    <RequireAccess allowed={(me) => me.nav.principals}>
      <PrincipalsList />
    </RequireAccess>
  );
}

function PrincipalsList() {
  const [params] = useSearchParams();
  const q = params.get("q") ?? "";
  const kinds = useMemo(() => parseKindParams(params), [params]);
  const [page, setPage] = usePageParam();
  const list = usePrincipalList({ q, kinds, page });
  const total = usePrincipalTotal();

  const emptyMessage =
    kinds.length > 0
      ? "No principals match these filters."
      : q
        ? `No principals match “${q}”.`
        : "No principals yet.";

  return (
    <>
      <ControlTabs />
      <PageHeader
        title="Principals"
        subtitle={total.data === undefined ? " " : `${pluralize(total.data, "principal")} total.`}
        actions={
          <Button asChild>
            <Link to="/console/principals/new">Add Principal</Link>
          </Button>
        }
      />
      <PrincipalFilters q={q} kinds={kinds} />
      {!list.isError && total.isError && (
        <ErrorAlert>Could not load the principal count: {errorMessage(total.error)}</ErrorAlert>
      )}
      {list.isError ? (
        <ErrorAlert>Could not load principals: {errorMessage(list.error)}</ErrorAlert>
      ) : (
        <DataTable
          fixed
          minWidth="min-w-[48rem]"
          caption="Principals"
          columns={columns}
          rows={list.data?.data}
          loading={list.isLoading}
          rowKey={(principal) => principal.id}
          empty={emptyMessage}
          pagination={list.data ? { meta: list.data.meta, unit: "principal", onPageChange: setPage } : undefined}
        />
      )}
    </>
  );
}

export function PrincipalFilters({ q, kinds }: { q: string; kinds: readonly PrincipalKind[] }) {
  const [, setParams] = useSearchParams();
  const [value, setValue] = useState(q);
  const [synced, setSynced] = useState(q);
  if (synced !== q) {
    setSynced(q);
    setValue(q);
  }

  const updateParams = (mutate: (next: URLSearchParams) => void) =>
    setParams(
      (prev) => {
        const copy = new URLSearchParams(prev);
        copy.delete("page");
        mutate(copy);
        return copy;
      },
      { preventScrollReset: true },
    );

  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    updateParams((next) => {
      if (value.trim()) next.set("q", value.trim());
      else next.delete("q");
    });
  };

  const toggleKind = (kind: PrincipalKind) => {
    updateParams((next) => {
      const current = new Set(parseKindParams(next));
      if (current.has(kind)) current.delete(kind);
      else current.add(kind);
      next.delete("kind");
      for (const slug of PRINCIPAL_KIND_SLUGS) {
        if (current.has(slug)) next.append("kind", slug);
      }
    });
  };

  const clearKinds = () => {
    updateParams((next) => {
      next.delete("kind");
    });
  };

  const clearAll = () => {
    setValue("");
    updateParams((next) => {
      next.delete("q");
      next.delete("kind");
    });
  };

  const hasFilters = Boolean(q || kinds.length > 0);

  return (
    <form role="search" onSubmit={onSubmit} className="mb-4 flex flex-wrap items-center gap-2">
      <div className="relative w-full sm:max-w-md">
        <span className="pointer-events-none absolute inset-y-0 left-0 flex items-center pl-3 text-muted-foreground">
          <Search className="size-4" aria-hidden="true" />
        </span>
        <Input
          type="search"
          value={value}
          onChange={(event) => setValue(event.target.value)}
          placeholder="Search names or foreign IDs"
          aria-label="Search principals"
          className="pl-9"
        />
      </div>
      <KindFilterDropdown selected={kinds} onToggle={toggleKind} onClear={clearKinds} />
      <Button type="submit" variant="outline">
        Search
      </Button>
      {hasFilters && (
        <Button type="button" variant="ghost" onClick={clearAll} className="text-muted-foreground">
          Clear
        </Button>
      )}
    </form>
  );
}

function KindFilterDropdown({
  selected,
  onToggle,
  onClear,
}: {
  selected: readonly PrincipalKind[];
  onToggle: (kind: PrincipalKind) => void;
  onClear: () => void;
}) {
  const selectedSet = useMemo(() => new Set(selected), [selected]);

  return (
    <Popover>
      <PopoverTrigger asChild>
        <Button type="button" variant="outline" aria-label="Filter principals by kind" className="gap-1.5 font-normal">
          <ListFilter className="size-4 text-muted-foreground" aria-hidden="true" />
          <span>Kind</span>
          {selected.length > 0 && (
            <Badge variant="secondary" className="ml-0.5 rounded-sm px-1.5 py-0 text-xs font-normal">
              {selected.length === 1 && selected[0] ? principalKindLabel(selected[0]) : `${selected.length} selected`}
            </Badge>
          )}
          <ChevronDown className="size-4 text-muted-foreground" aria-hidden="true" />
        </Button>
      </PopoverTrigger>
      <PopoverContent align="start" className="w-56 p-1">
        <div role="group" aria-label="Principal kinds" className="max-h-96 overflow-y-auto py-0.5">
          {PRINCIPAL_KIND_SLUGS.map((kind) => (
            <label
              key={kind}
              className="flex cursor-pointer items-center gap-2.5 rounded-sm px-2 py-1.5 text-sm select-none hover:bg-accent hover:text-accent-foreground"
            >
              <Checkbox checked={selectedSet.has(kind)} onCheckedChange={() => onToggle(kind)} />
              <span className="truncate">{principalKindLabel(kind)}</span>
            </label>
          ))}
        </div>
        {selected.length > 0 && (
          <div className="mt-1 border-t pt-1">
            <button
              type="button"
              onClick={onClear}
              className="w-full rounded-sm px-2 py-1.5 text-center text-xs text-muted-foreground hover:bg-accent hover:text-accent-foreground"
            >
              Clear selection
            </button>
          </div>
        )}
      </PopoverContent>
    </Popover>
  );
}
