import { T, useGT } from "gt-react";
import {
  CheckIcon,
  CopyIcon,
  DownloadIcon,
  Maximize2Icon,
  Minimize2Icon,
  XIcon,
} from "lucide-react";
import { useState } from "react";

import { Button } from "../ui/button";
import { cn } from "~/lib/utils";

export interface ArtifactVersion {
  readonly version: number;
  readonly label?: string | undefined;
  readonly content: string;
  readonly createdAt?: string | undefined;
}

export interface UnifiedArtifact {
  readonly id: string;
  readonly title: string;
  readonly kind: "html" | "claude-artifact" | "mcp-app" | "markdown" | "code";
  readonly versions: ReadonlyArray<ArtifactVersion>;
  readonly previewUrl?: string | null | undefined;
}

export function ArtifactPanel(props: {
  readonly artifact: UnifiedArtifact;
  readonly onClose: () => void;
  readonly className?: string;
}) {
  const gt = useGT();
  const { artifact, onClose } = props;
  const [tab, setTab] = useState<"preview" | "code">("preview");
  const [fullscreen, setFullscreen] = useState(false);
  const [copied, setCopied] = useState(false);
  const [versionIndex, setVersionIndex] = useState(() => Math.max(0, artifact.versions.length - 1));
  const activeVersion =
    artifact.versions[versionIndex] ?? artifact.versions[artifact.versions.length - 1];
  const content = activeVersion?.content ?? "";

  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(content);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    } catch {
      // Clipboard may be unavailable in restricted contexts.
    }
  };

  const handleDownload = () => {
    const ext = artifact.kind === "html" ? "html" : artifact.kind === "markdown" ? "md" : "txt";
    const safeName =
      artifact.title
        .toLowerCase()
        .replace(/[^a-z0-9-_]+/g, "-")
        .replace(/^-|-$/g, "") || "artifact";
    const blob = new Blob([content], { type: "text/plain;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = `${safeName}-v${activeVersion?.version ?? 1}.${ext}`;
    link.click();
    URL.revokeObjectURL(url);
  };

  return (
    <aside
      data-artifact-panel
      className={cn(
        "flex h-full min-h-0 flex-col border-l border-border bg-background",
        fullscreen && "fixed inset-0 z-50 border-l-0",
        props.className,
      )}
    >
      <div className="flex h-10 shrink-0 items-center justify-between gap-2 border-b border-border px-3">
        <div className="flex min-w-0 items-center gap-2">
          <span className="truncate font-medium text-sm text-foreground">{artifact.title}</span>
          {artifact.versions.length > 1 ? (
            <select
              aria-label={gt`Artifact version`}
              value={versionIndex}
              onChange={(event) => setVersionIndex(Number(event.currentTarget.value))}
              className="rounded border border-border bg-muted/40 px-1.5 py-0.5 text-2xs text-foreground"
            >
              {artifact.versions.map((v, i) => (
                <option key={v.version} value={i}>
                  v{v.version}
                  {v.label ? ` · ${v.label}` : ""}
                </option>
              ))}
            </select>
          ) : null}
        </div>
        <div className="flex shrink-0 items-center gap-1">
          <div
            role="tablist"
            aria-label={gt`Artifact view`}
            className="inline-flex items-center rounded-md border border-border bg-muted/40 p-0.5 text-2xs"
          >
            <button
              type="button"
              role="tab"
              aria-selected={tab === "preview"}
              onClick={() => setTab("preview")}
              className={cn(
                "rounded px-2 py-0.5 font-medium",
                tab === "preview"
                  ? "bg-background text-foreground shadow-xs"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              <T>Preview</T>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={tab === "code"}
              onClick={() => setTab("code")}
              className={cn(
                "rounded px-2 py-0.5 font-medium",
                tab === "code"
                  ? "bg-background text-foreground shadow-xs"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              <T>Code</T>
            </button>
          </div>
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            aria-label={gt`Copy artifact`}
            onClick={() => {
              void handleCopy();
            }}
          >
            {copied ? <CheckIcon className="size-3.5" /> : <CopyIcon className="size-3.5" />}
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            aria-label={gt`Export artifact`}
            onClick={handleDownload}
          >
            <DownloadIcon className="size-3.5" />
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            aria-label={fullscreen ? gt`Exit full screen` : gt`Open full screen`}
            onClick={() => setFullscreen((prev) => !prev)}
          >
            {fullscreen ? (
              <Minimize2Icon className="size-3.5" />
            ) : (
              <Maximize2Icon className="size-3.5" />
            )}
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            aria-label={gt`Close artifact`}
            onClick={onClose}
          >
            <XIcon className="size-3.5" />
          </Button>
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        {tab === "code" ? (
          <pre className="m-0 p-3 font-mono text-xs leading-relaxed text-foreground whitespace-pre-wrap break-words">
            {content}
          </pre>
        ) : artifact.kind === "html" && artifact.previewUrl ? (
          <iframe
            title={artifact.title}
            src={artifact.previewUrl}
            sandbox="allow-scripts allow-forms"
            className="block size-full border-0 bg-background"
          />
        ) : artifact.kind === "html" && content ? (
          <iframe
            title={artifact.title}
            srcDoc={content}
            sandbox="allow-scripts allow-forms"
            className="block size-full border-0 bg-background"
          />
        ) : (
          <pre className="m-0 p-3 font-sans text-sm leading-relaxed text-foreground whitespace-pre-wrap break-words">
            {content}
          </pre>
        )}
      </div>
    </aside>
  );
}
