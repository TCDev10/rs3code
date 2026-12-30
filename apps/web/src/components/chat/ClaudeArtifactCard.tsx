import { T, useGT } from "gt-react";
import { FileCode2Icon, ExternalLinkIcon } from "lucide-react";

import { Button } from "../ui/button";

export interface ClaudeArtifactCardProps {
  readonly title: string;
  readonly kind?: string;
  readonly version?: number;
  readonly onOpen: () => void;
}

/**
 * Compact timeline link card for a Claude artifact that opens the unified ArtifactPanel.
 */
export function ClaudeArtifactCard(props: ClaudeArtifactCardProps) {
  const gt = useGT();
  return (
    <div
      data-claude-artifact-card
      className="flex items-center justify-between gap-3 rounded-lg border border-border bg-card px-3 py-2"
    >
      <div className="flex min-w-0 items-center gap-2.5">
        <FileCode2Icon className="size-4 shrink-0 text-primary" />
        <div className="min-w-0">
          <div className="truncate font-medium text-xs text-foreground">{props.title}</div>
          <div className="text-2xs text-muted-foreground">
            {props.kind ?? <T>Artifact</T>}
            {props.version !== undefined ? ` · v${props.version}` : null}
          </div>
        </div>
      </div>
      <Button
        type="button"
        variant="ghost"
        size="sm"
        aria-label={gt`Open artifact`}
        onClick={props.onOpen}
      >
        <ExternalLinkIcon className="me-1 size-3.5" />
        <T>Open</T>
      </Button>
    </div>
  );
}
