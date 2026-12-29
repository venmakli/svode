import { LoaderCircle } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { SheetFooter } from "@/components/ui/sheet";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import type { GitCommitRefusal } from "@/features/git/editor";
import {
  RepositoryAccessInlineRecovery,
  RepositoryAccessPrimaryButton,
  gitSaveErrorDescription,
  repositoryAccessPresentation,
} from "@/features/git";
import * as m from "@/paraglide/messages.js";
import type { useChangesSave } from "../hooks/use-changes-save";

export function ChangesSaveFooter({
  save,
  dirty,
  confirmed,
  incomplete,
  fileScope,
  onChooseVersion,
  agent,
}: {
  save: ReturnType<typeof useChangesSave>;
  dirty: boolean;
  confirmed: boolean;
  incomplete: boolean;
  fileScope: boolean;
  /** Leaves "Changes" for the version choice of the Page a refusal names. */
  onChooseVersion: (refusal: GitCommitRefusal) => void;
  /** «Зафиксировать с агентом» (Stage 11 1.10). */
  agent: CommitWithAgentAction;
}) {
  const hint =
    typeof navigator !== "undefined" && /Mac/i.test(navigator.platform)
      ? fileScope
        ? "⌘S"
        : "⇧⌘S"
      : fileScope
        ? "Ctrl+S"
        : "Ctrl+Shift+S";
  if (!dirty && !save.error && !save.saving && !save.refusal) return null;
  const { refusal } = save;
  return (
    <SheetFooter className="shrink-0 border-t">
      {refusal ? (
        <Alert data-changes-commit-refused>
          <AlertDescription className="flex min-w-0 flex-col items-start gap-2 [overflow-wrap:anywhere]">
            <span>
              {m.git_commit_refused_source_conflict({ title: refusal.title })}
            </span>
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => onChooseVersion(refusal)}
            >
              {m.git_commit_refused_choose_version()}
            </Button>
          </AlertDescription>
        </Alert>
      ) : null}
      {save.error ? (
        <Alert variant="destructive">
          <AlertDescription className="flex min-w-0 flex-col gap-1 [overflow-wrap:anywhere]">
            <span>
              {save.error.outcome === "partial"
                ? m.changes_partial()
                : m.changes_save_failed()}
            </span>
            <span>{gitSaveErrorDescription(save.error)}</span>
          </AlertDescription>
        </Alert>
      ) : null}
      {!save.editable ? (
        <p className="text-sm text-muted-foreground">
          {save.access.loading || save.access.verifying
            ? m.changes_access_pending()
            : repositoryAccessPresentation(save.access).description}
        </p>
      ) : null}
      <RepositoryAccessInlineRecovery recovery={save.recovery} />
      <RepositoryAccessPrimaryButton
        recovery={save.recovery}
        disabled={
          !confirmed &&
          (save.recovery.readyToRetry || save.recovery.planChanged)
        }
      />
      <div className="flex min-w-0 gap-2">
        <Button
          className="min-w-0 flex-1"
          data-changes-commit
          disabled={!save.editable || save.saving || !confirmed}
          onClick={() => void save.save(!fileScope)}
        >
          {save.saving ? (
            <LoaderCircle className="animate-spin" data-icon="inline-start" />
          ) : null}
          <span className="truncate">
            {fileScope ? m.changes_save() : m.changes_save_all()}
          </span>
          <span className="ml-auto">{hint}</span>
        </Button>
        <CommitWithAgentButton
          agent={agent}
          dirty={dirty}
          confirmed={confirmed}
          incomplete={incomplete}
        />
      </div>
    </SheetFooter>
  );
}

export interface CommitWithAgentAction {
  /** A chat session can take the request; null while unknown. */
  available: boolean | null;
  preparing: boolean;
  onCommit: () => void;
}

/**
 * The secondary action right of «Зафиксировать»: the agent commits the
 * window's changes. Without changes or a chat session it is unavailable
 * and says why.
 */
function CommitWithAgentButton({
  agent,
  dirty,
  confirmed,
  incomplete,
}: {
  agent: CommitWithAgentAction;
  dirty: boolean;
  confirmed: boolean;
  incomplete: boolean;
}) {
  const reason =
    !dirty && confirmed && !incomplete
      ? m.changes_commit_with_agent_no_changes()
      : agent.available === false
        ? m.changes_commit_with_agent_unavailable()
        : null;
  const disabled =
    reason !== null ||
    agent.available !== true ||
    agent.preparing ||
    !confirmed ||
    !dirty;
  const button = (
    <Button
      type="button"
      variant="outline"
      className="shrink-0"
      disabled={disabled}
      onClick={agent.onCommit}
      data-commit-with-agent
    >
      {agent.preparing ? (
        <LoaderCircle className="animate-spin" data-icon="inline-start" />
      ) : null}
      {m.changes_commit_with_agent()}
    </Button>
  );
  if (!reason) return button;
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span
          tabIndex={0}
          className="inline-flex shrink-0"
          aria-label={`${m.changes_commit_with_agent()}. ${reason}`}
          data-commit-with-agent-reason
        >
          {button}
        </span>
      </TooltipTrigger>
      <TooltipContent>{reason}</TooltipContent>
    </Tooltip>
  );
}
