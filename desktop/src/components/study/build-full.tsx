import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogTitle,
} from "~/components/ui/alert-dialog";
import { StudyProgressBar } from "~/components/study/study-progress-bar";
import type { FullRunFacts } from "~/components/study/use-full-run-facts";
import type { FullRunKind } from "~/domain/full-run";
import { cn } from "~/lib/utils";

/** "Session limit · 38% used" with its bar; nothing when the provider reports no limits. */
export function FullRunUsage({ facts }: { facts: FullRunFacts }) {
  if (!facts.usage) {
    return null;
  }
  const used = Math.round(Math.max(0, Math.min(100, facts.usage.used_percent)));
  return (
    <div data-testid="build-full-usage" className="flex flex-col gap-1">
      <div className="flex justify-between text-caption text-muted-foreground">
        <span>{facts.usage.label} limit</span>
        <span>{used}% used</span>
      </div>
      <div className="flex">
        <StudyProgressBar ratio={used / 100} />
      </div>
    </div>
  );
}

/**
 * The confirm before a Build full run: what it does, the AI calls it makes, what it replaces and
 * keeps, and how much of the provider's limit is already used.
 */
export function BuildFullDialog({
  open,
  onOpenChange,
  kind,
  className,
  facts,
  onConfirm,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  kind: FullRunKind;
  className: string;
  facts: FullRunFacts;
  onConfirm: () => void;
}) {
  const items = kind === "deck" ? "cards" : "questions";
  return (
    <AlertDialog open={open} onOpenChange={onOpenChange}>
      <AlertDialogContent className="flex flex-col gap-3">
        <AlertDialogTitle>
          Build a full {kind} for {className}?
        </AlertDialogTitle>
        <AlertDialogDescription>
          Goes through every lecture topic by topic, then adds {items} that connect lectures. You
          get far more {items} than with Refresh, but it takes longer and uses much more of your
          provider&apos;s usage.
        </AlertDialogDescription>
        <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 rounded-lg bg-muted px-3 py-2.5 text-small">
          <dt className="text-muted-foreground">AI calls</dt>
          <dd data-testid="build-full-calls" className="flex items-center gap-2 font-medium">
            At least {facts.calls}
            <HighUsageBadge />
          </dd>
          <dt className="text-muted-foreground">Lectures</dt>
          <dd data-testid="build-full-lectures" className="font-medium">
            {facts.lectures}, every topic
          </dd>
          <dt className="text-muted-foreground">Replaces</dt>
          <dd className="font-medium">{items} from earlier whole-class runs</dd>
          <dt className="text-muted-foreground">Keeps</dt>
          <dd className="font-medium">your own and chat {items}, and your progress</dd>
        </dl>
        <FullRunUsage facts={facts} />
        <AlertDialogFooter>
          <AlertDialogCancel>Cancel</AlertDialogCancel>
          <AlertDialogAction onClick={onConfirm}>Build full {kind}</AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

export function HighUsageBadge() {
  return (
    <span className="rounded-full bg-destructive-surface px-2 py-0.5 text-caption font-medium text-destructive">
      High usage
    </span>
  );
}

/** The empty state's size picker: a quick set (one call) or the full one (every topic). */
export function FullRunPicker({
  kind,
  facts,
  full,
  onChange,
  disabled,
}: {
  kind: FullRunKind;
  facts: FullRunFacts;
  full: boolean;
  onChange: (full: boolean) => void;
  disabled: boolean;
}) {
  const items = kind === "deck" ? "cards" : "questions";
  const quickName = kind === "deck" ? "Quick deck" : "Quick quiz";
  const fullName = kind === "deck" ? "Full deck" : "Full quiz";
  const choices = [
    {
      full: false,
      name: quickName,
      calls: "Fewest AI calls",
      text: "The main ideas of the class.",
      bar: "w-1/12",
      note: "Light usage",
    },
    {
      full: true,
      name: fullName,
      calls: `At least ${facts.calls} AI calls`,
      text: `Every topic of all ${facts.lectures} lectures, plus ${items} that connect them.`,
      bar: "w-5/6",
      note: `Much more usage than a quick ${kind}`,
    },
  ];
  return (
    <div role="radiogroup" aria-label={`${kind === "deck" ? "Deck" : "Quiz"} size`} className="grid w-full gap-2 text-left sm:grid-cols-2">
      {choices.map((choice) => {
        const selected = choice.full === full;
        return (
          <button
            key={choice.name}
            type="button"
            role="radio"
            aria-checked={selected}
            disabled={disabled}
            onClick={() => onChange(choice.full)}
            className={cn(
              "flex flex-col gap-1.5 rounded-lg border bg-background p-3 text-left transition-colors disabled:opacity-60",
              selected ? "border-primary ring-1 ring-primary" : "border-border hover:bg-muted",
            )}
          >
            <span className="flex items-center justify-between gap-2 font-medium text-foreground">
              {choice.name}
              {choice.full ? (
                <span className="rounded-full bg-destructive-surface px-2 py-0.5 text-caption text-destructive">
                  {choice.calls}
                </span>
              ) : (
                <span className="text-caption text-faint-foreground">{choice.calls}</span>
              )}
            </span>
            <span className="text-small text-muted-foreground">{choice.text}</span>
            <span className="h-1.5 overflow-hidden rounded-full bg-muted">
              <span
                className={cn(
                  "block h-full",
                  choice.bar,
                  choice.full ? "bg-destructive" : "bg-primary",
                )}
              />
            </span>
            <span className="text-caption text-faint-foreground">{choice.note}</span>
          </button>
        );
      })}
    </div>
  );
}
