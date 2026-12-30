import { T, useGT } from "gt-react";
import { PencilIcon, PlusIcon, SearchIcon, Trash2Icon } from "lucide-react";
import { useEffect, useState } from "react";

import { Button } from "../ui/button";
import { Input } from "../ui/input";
import { Textarea } from "../ui/textarea";

export interface MemoryItem {
  readonly id: string;
  readonly scopeKind: "profile" | "project";
  readonly scopeId: string;
  readonly title: string;
  readonly content: string;
  readonly tags: ReadonlyArray<string>;
  readonly createdAt: string;
  readonly updatedAt: string;
}

export interface MemoriesSettingsSectionProps {
  readonly scopeKind?: "profile" | "project";
  readonly scopeId?: string;
  readonly listMemories: (input: {
    scopeKind?: string;
    scopeId?: string;
    query?: string;
  }) => Promise<{ memories: ReadonlyArray<MemoryItem> }>;
  readonly createMemory: (input: {
    scopeKind: "profile" | "project";
    scopeId: string;
    title: string;
    content: string;
    tags: ReadonlyArray<string>;
  }) => Promise<{ memory: MemoryItem }>;
  readonly updateMemory: (input: {
    id: string;
    title?: string;
    content?: string;
    tags?: ReadonlyArray<string>;
  }) => Promise<{ memory: MemoryItem }>;
  readonly deleteMemory: (input: { id: string }) => Promise<{ deleted: boolean }>;
}

/**
 * Cross-chat memory CRUD section (Fase 5). Backed by SQLite `memories.*` RPCs.
 */
export function MemoriesSettingsSection(props: MemoriesSettingsSectionProps) {
  const gt = useGT();
  const { listMemories, createMemory, updateMemory, deleteMemory } = props;
  const scopeKind = props.scopeKind ?? "profile";
  const scopeId = props.scopeId ?? "default";

  const [items, setItems] = useState<ReadonlyArray<MemoryItem>>([]);
  const [query, setQuery] = useState("");
  const [loading, setLoading] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [title, setTitle] = useState("");
  const [content, setContent] = useState("");
  const [tagsText, setTagsText] = useState("");
  const [error, setError] = useState<string | null>(null);

  const reload = async (search?: string) => {
    setLoading(true);
    setError(null);
    try {
      const res = await listMemories({
        scopeKind,
        scopeId,
        ...(search && search.trim().length > 0 ? { query: search.trim() } : {}),
      });
      setItems(res.memories ?? []);
    } catch (err) {
      setError(err instanceof Error ? err.message : gt`Failed to load memories.`);
    } finally {
      setLoading(false);
    }
  };

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- fetches persisted memories from server when scope or query changes
  useEffect(() => {
    let cancelled = false;
    void listMemories({
      scopeKind,
      scopeId,
      ...(query.trim().length > 0 ? { query: query.trim() } : {}),
    })
      .then((res) => {
        if (!cancelled) setItems(res.memories ?? []);
      })
      .catch((err) => {
        if (!cancelled) {
          setError(err instanceof Error ? err.message : gt`Failed to load memories.`);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [listMemories, scopeKind, scopeId, query, gt]);

  const resetForm = () => {
    setEditingId(null);
    setTitle("");
    setContent("");
    setTagsText("");
  };

  const handleSave = async () => {
    const trimmedTitle = title.trim();
    const trimmedContent = content.trim();
    if (!trimmedTitle || !trimmedContent) {
      setError(gt`Title and content are required.`);
      return;
    }
    const tags = tagsText
      .split(",")
      .map((tag) => tag.trim())
      .filter((tag) => tag.length > 0);
    setError(null);
    try {
      if (editingId) {
        await updateMemory({ id: editingId, title: trimmedTitle, content: trimmedContent, tags });
      } else {
        await createMemory({
          scopeKind,
          scopeId,
          title: trimmedTitle,
          content: trimmedContent,
          tags,
        });
      }
      resetForm();
      await reload(query);
    } catch (err) {
      setError(err instanceof Error ? err.message : gt`Failed to save memory.`);
    }
  };

  const handleEdit = (item: MemoryItem) => {
    setEditingId(item.id);
    setTitle(item.title);
    setContent(item.content);
    setTagsText(item.tags.join(", "));
  };

  const handleDelete = async (id: string) => {
    setError(null);
    try {
      await deleteMemory({ id });
      if (editingId === id) resetForm();
      await reload(query);
    } catch (err) {
      setError(err instanceof Error ? err.message : gt`Failed to delete memory.`);
    }
  };

  return (
    <section
      data-memories-settings
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
    >
      <div className="flex items-center justify-between gap-2">
        <div>
          <h3 className="font-medium text-sm text-foreground">
            <T>Memories</T>
          </h3>
          <p className="text-xs text-muted-foreground">
            <T>Persistent notes shared across chats in this scope.</T>
          </p>
        </div>
        <div className="flex w-52 items-center gap-1.5">
          <SearchIcon className="size-3.5 shrink-0 text-muted-foreground" />
          <Input
            value={query}
            onChange={(event) => setQuery(event.currentTarget.value)}
            placeholder={gt`Search memories…`}
            size="sm"
          />
        </div>
      </div>

      {error ? (
        <p role="alert" className="text-xs text-destructive">
          {error}
        </p>
      ) : null}

      <div className="flex flex-col gap-2 rounded-md border border-border/70 bg-muted/30 p-3">
        <Input
          value={title}
          onChange={(event) => setTitle(event.currentTarget.value)}
          placeholder={gt`Memory title`}
          size="sm"
        />
        <Textarea
          value={content}
          onChange={(event) => setContent(event.currentTarget.value)}
          placeholder={gt`What should be remembered across conversations?`}
          className="min-h-16"
        />
        <div className="flex items-center gap-2">
          <Input
            value={tagsText}
            onChange={(event) => setTagsText(event.currentTarget.value)}
            placeholder={gt`Tags (comma-separated)`}
            size="sm"
            className="flex-1"
          />
          {editingId ? (
            <Button type="button" variant="ghost" size="sm" onClick={resetForm}>
              <T>Cancel</T>
            </Button>
          ) : null}
          <Button type="button" size="sm" onClick={() => void handleSave()}>
            <PlusIcon className="me-1 size-3.5" />
            {editingId ? <T>Update</T> : <T>Add memory</T>}
          </Button>
        </div>
      </div>

      {loading ? (
        <p className="text-xs text-muted-foreground">
          <T>Loading…</T>
        </p>
      ) : items.length === 0 ? (
        <p className="text-xs text-muted-foreground">
          <T>No memories saved yet.</T>
        </p>
      ) : (
        <ul className="flex flex-col gap-2">
          {items.map((item) => (
            <li
              key={item.id}
              className="flex items-start justify-between gap-3 rounded-md border border-border/70 bg-background p-2.5"
            >
              <div className="min-w-0 flex-1">
                <div className="font-medium text-xs text-foreground">{item.title}</div>
                <p className="mt-0.5 text-xs text-muted-foreground whitespace-pre-wrap break-words">
                  {item.content}
                </p>
                {item.tags.length > 0 ? (
                  <div className="mt-1.5 flex flex-wrap gap-1">
                    {item.tags.map((tag) => (
                      <span
                        key={tag}
                        className="rounded bg-muted px-1.5 py-0.5 text-2xs text-muted-foreground"
                      >
                        {tag}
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
                  aria-label={gt`Edit memory`}
                  onClick={() => handleEdit(item)}
                >
                  <PencilIcon className="size-3.5" />
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-xs"
                  aria-label={gt`Delete memory`}
                  onClick={() => void handleDelete(item.id)}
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
