import { T, useGT } from "gt-react";
import { FolderPlusIcon, PencilIcon, Trash2Icon } from "lucide-react";
import { useEffect, useState } from "react";

import { Button } from "../ui/button";
import { Input } from "../ui/input";
import { Textarea } from "../ui/textarea";

export interface ChatProjectItem {
  readonly id: string;
  readonly name: string;
  readonly instructions: string;
  readonly contextFiles: ReadonlyArray<string>;
  readonly createdAt: string;
  readonly updatedAt: string;
}

export interface ChatProjectsSectionProps {
  readonly listProjects: () => Promise<{ projects: ReadonlyArray<ChatProjectItem> }>;
  readonly createProject: (input: {
    name: string;
    instructions: string;
    contextFiles: ReadonlyArray<string>;
  }) => Promise<{ project: ChatProjectItem }>;
  readonly updateProject: (input: {
    id: string;
    name?: string;
    instructions?: string;
    contextFiles?: ReadonlyArray<string>;
  }) => Promise<{ project: ChatProjectItem }>;
  readonly deleteProject: (input: { id: string }) => Promise<{ deleted: boolean }>;
}

/**
 * CRUD section for Chat projects with system instructions and context files.
 */
export function ChatProjectsSection(props: ChatProjectsSectionProps) {
  const gt = useGT();
  const { listProjects, createProject, updateProject, deleteProject } = props;
  const [projects, setProjects] = useState<ReadonlyArray<ChatProjectItem>>([]);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [instructions, setInstructions] = useState("");
  const [filesText, setFilesText] = useState("");
  const [error, setError] = useState<string | null>(null);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- loads persisted chat projects on mount
  useEffect(() => {
    let cancelled = false;
    void listProjects()
      .then((res) => {
        if (!cancelled) setProjects(res.projects ?? []);
      })
      .catch((err) => {
        if (!cancelled) {
          setError(err instanceof Error ? err.message : gt`Failed to load chat projects.`);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [listProjects, gt]);

  const reload = async () => {
    try {
      const res = await listProjects();
      setProjects(res.projects ?? []);
    } catch (err) {
      setError(err instanceof Error ? err.message : gt`Failed to load chat projects.`);
    }
  };

  const resetForm = () => {
    setEditingId(null);
    setName("");
    setInstructions("");
    setFilesText("");
  };

  const handleSave = async () => {
    const trimmedName = name.trim();
    if (!trimmedName) {
      setError(gt`Project name is required.`);
      return;
    }
    const contextFiles = filesText
      .split(",")
      .map((f) => f.trim())
      .filter((f) => f.length > 0);
    setError(null);
    try {
      if (editingId) {
        await updateProject({ id: editingId, name: trimmedName, instructions, contextFiles });
      } else {
        await createProject({ name: trimmedName, instructions, contextFiles });
      }
      resetForm();
      await reload();
    } catch (err) {
      setError(err instanceof Error ? err.message : gt`Failed to save chat project.`);
    }
  };

  return (
    <section
      data-chat-projects-settings
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
    >
      <div>
        <h3 className="font-medium text-sm text-foreground">
          <T>Chat projects</T>
        </h3>
        <p className="text-xs text-muted-foreground">
          <T>Group non-code conversations with shared instructions and context files.</T>
        </p>
      </div>

      {error ? (
        <p role="alert" className="text-xs text-destructive">
          {error}
        </p>
      ) : null}

      <div className="flex flex-col gap-2 rounded-md border border-border/70 bg-muted/30 p-3">
        <Input
          value={name}
          onChange={(event) => setName(event.currentTarget.value)}
          placeholder={gt`Chat project name`}
          size="sm"
        />
        <Textarea
          value={instructions}
          onChange={(event) => setInstructions(event.currentTarget.value)}
          placeholder={gt`System instructions for chats in this project…`}
          className="min-h-16"
        />
        <div className="flex items-center gap-2">
          <Input
            value={filesText}
            onChange={(event) => setFilesText(event.currentTarget.value)}
            placeholder={gt`Context file paths (comma-separated)`}
            size="sm"
            className="flex-1"
          />
          {editingId ? (
            <Button type="button" variant="ghost" size="sm" onClick={resetForm}>
              <T>Cancel</T>
            </Button>
          ) : null}
          <Button type="button" size="sm" onClick={() => void handleSave()}>
            <FolderPlusIcon className="me-1 size-3.5" />
            {editingId ? <T>Update</T> : <T>Create project</T>}
          </Button>
        </div>
      </div>

      {projects.length === 0 ? (
        <p className="text-xs text-muted-foreground">
          <T>No chat projects yet.</T>
        </p>
      ) : (
        <ul className="flex flex-col gap-2">
          {projects.map((project) => (
            <li
              key={project.id}
              className="flex items-start justify-between gap-3 rounded-md border border-border/70 bg-background p-2.5"
            >
              <div className="min-w-0 flex-1">
                <div className="font-medium text-xs text-foreground">{project.name}</div>
                {project.instructions ? (
                  <p className="mt-0.5 text-xs text-muted-foreground whitespace-pre-wrap break-words">
                    {project.instructions}
                  </p>
                ) : null}
                {project.contextFiles.length > 0 ? (
                  <div className="mt-1.5 flex flex-wrap gap-1">
                    {project.contextFiles.map((file) => (
                      <span
                        key={file}
                        className="rounded bg-muted px-1.5 py-0.5 text-2xs text-muted-foreground"
                      >
                        {file}
                      </span>
                    ))}
                  </div>
                ) : null}
              </div>
              <div className="flex shrink-0 items-center gap-1">
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-xs"
                  aria-label={gt`Edit chat project`}
                  onClick={() => {
                    setEditingId(project.id);
                    setName(project.name);
                    setInstructions(project.instructions);
                    setFilesText(project.contextFiles.join(", "));
                  }}
                >
                  <PencilIcon className="size-3.5" />
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-xs"
                  aria-label={gt`Delete chat project`}
                  onClick={() => {
                    void deleteProject({ id: project.id }).then(() => reload());
                  }}
                >
                  <Trash2Icon className="size-3.5" />
                </Button>
              </div>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
