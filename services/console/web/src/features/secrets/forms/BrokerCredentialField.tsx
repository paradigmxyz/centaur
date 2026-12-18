import { Check, ChevronsUpDown } from "lucide-react";
import { useDeferredValue, useState, type ReactNode } from "react";
import { useController, type Control, type FieldPath, type FieldValues } from "react-hook-form";

import { StatusBadge, credentialStatusTone } from "@/components/badges";
import { FieldShell, fieldId } from "@/components/form/fields";
import { Button } from "@/components/ui/button";
import { Command, CommandEmpty, CommandGroup, CommandInput, CommandItem, CommandList } from "@/components/ui/command";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { credentialTitle, useCredentialSearch, type BrokerCredential } from "@/features/credentials/api";
import { errorMessage } from "@/lib/api";
import { cn } from "@/lib/utils";

interface BrokerCredentialFieldProps<T extends FieldValues> {
  control: Control<T>;
  name: FieldPath<T>;
  label: ReactNode;
  hint?: ReactNode;
  className?: string;
  disabled?: boolean;
}

function matchesValue(credential: BrokerCredential, value: string): boolean {
  return credential.id === value || (credential.foreign_id !== null && credential.foreign_id === value);
}

function credentialSubtitle(credential: BrokerCredential): string {
  const parts: string[] = [];
  const title = credentialTitle(credential);
  if (credential.id !== title) parts.push(credential.id);
  if (credential.foreign_id && credential.foreign_id !== title) parts.push(credential.foreign_id);
  if (credential.provider_email) parts.push(credential.provider_email);
  return parts.join(" · ");
}

export function BrokerCredentialField<T extends FieldValues>({
  control,
  name,
  label,
  hint,
  className,
  disabled,
}: BrokerCredentialFieldProps<T>) {
  const { field, fieldState } = useController({ control, name });
  const id = fieldId(name);
  const value = typeof field.value === "string" ? field.value : "";

  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [picked, setPicked] = useState<BrokerCredential | null>(null);
  const deferred = useDeferredValue(query.trim());
  const credentials = useCredentialSearch(deferred, open);
  const rows = credentials.data?.data ?? [];
  const total = credentials.data?.meta.total ?? 0;

  const known =
    value && picked && matchesValue(picked, value)
      ? picked
      : value
        ? (rows.find((credential) => matchesValue(credential, value)) ?? null)
        : null;
  const lookup = useCredentialSearch(value, Boolean(value) && !known);
  const selected = known ?? (value ? (lookup.data?.data.find((credential) => matchesValue(credential, value)) ?? null) : null);

  const triggerText = selected
    ? credentialTitle(selected) === selected.id
      ? selected.id
      : `${credentialTitle(selected)} (${selected.id})`
    : value || "Select a credential";

  return (
    <FieldShell id={id} label={label} hint={hint} error={fieldState.error?.message} className={className}>
      <Popover open={open} onOpenChange={setOpen}>
        <PopoverTrigger asChild>
          <Button
            id={id}
            type="button"
            variant="outline"
            role="combobox"
            aria-expanded={open}
            aria-invalid={fieldState.invalid || undefined}
            aria-describedby={fieldState.error ? `${id}-error` : undefined}
            disabled={disabled}
            onBlur={field.onBlur}
            className={cn(
              "h-9 w-full justify-between px-3 font-normal",
              !value && "text-muted-foreground",
            )}
          >
            <span className="truncate">{triggerText}</span>
            <ChevronsUpDown className="size-4 shrink-0 opacity-50" />
          </Button>
        </PopoverTrigger>
        <PopoverContent className="w-(--radix-popover-trigger-width) min-w-[min(24rem,90vw)] p-0" align="start">
          <Command shouldFilter={false}>
            <CommandInput placeholder="Search credentials" value={query} onValueChange={setQuery} />
            <CommandList>
              {credentials.isError ? (
                <p role="alert" className="px-3 py-4 text-sm text-destructive">
                  Could not load credentials: {errorMessage(credentials.error)}
                </p>
              ) : (
                <CommandEmpty>{credentials.isLoading ? "Loading…" : "No credentials found."}</CommandEmpty>
              )}
              {!credentials.isError && rows.length > 0 && (
                <CommandGroup>
                  {rows.map((credential) => {
                    const isSelected = Boolean(value) && matchesValue(credential, value);
                    const subtitle = credentialSubtitle(credential);
                    return (
                      <CommandItem
                        key={credential.id}
                        value={credential.id}
                        onSelect={() => {
                          setPicked(credential);
                          field.onChange(credential.id);
                          setOpen(false);
                        }}
                        className="flex items-start gap-2 py-2"
                      >
                        <Check className={cn("mt-0.5 size-4 shrink-0", isSelected ? "opacity-100" : "opacity-0")} />
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-2">
                            <span className="truncate font-medium">{credentialTitle(credential)}</span>
                            <StatusBadge tone={credentialStatusTone(credential.status)}>{credential.status}</StatusBadge>
                          </div>
                          {subtitle && <div className="truncate font-mono text-xs text-muted-foreground">{subtitle}</div>}
                        </div>
                      </CommandItem>
                    );
                  })}
                </CommandGroup>
              )}
              {!credentials.isError && total > rows.length && (
                <p className="px-3 py-2 text-xs text-muted-foreground">
                  Showing {rows.length} of {total} credentials. Search to find the rest.
                </p>
              )}
            </CommandList>
          </Command>
        </PopoverContent>
      </Popover>
    </FieldShell>
  );
}
