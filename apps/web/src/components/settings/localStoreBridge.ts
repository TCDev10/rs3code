import type { ChatProjectItem } from "./ChatProjectsSection";
import type { MemoryItem } from "./MemoriesSettingsSection";
import type { ManagedSkillEntry } from "./SkillManagerSection";

const MEMORIES_STORAGE_KEY = "rs3code.memories.v1";
const CHAT_PROJECTS_STORAGE_KEY = "rs3code.chatProjects.v1";
const SKILLS_STORAGE_KEY = "rs3code.skills.v1";

function readJsonArray<T>(key: string): ReadonlyArray<T> {
  if (typeof window === "undefined") return [];
  try {
    const raw = window.localStorage.getItem(key);
    if (!raw) return [];
    const parsed = JSON.parse(raw) as unknown;
    return Array.isArray(parsed) ? (parsed as ReadonlyArray<T>) : [];
  } catch {
    return [];
  }
}

function writeJsonArray<T>(key: string, items: ReadonlyArray<T>): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(key, JSON.stringify(items));
  } catch {
    // Storage may be unavailable in restricted contexts.
  }
}

function newId(prefix: string): string {
  return `${prefix}:${Date.now()}-${Math.random().toString(16).slice(2)}`;
}

async function apiRequest<T>(path: string, init?: RequestInit): Promise<T | null> {
  if (typeof window === "undefined") return null;
  try {
    const token = await window.desktopBridge?.getLocalEnvironmentBearerToken?.().catch(() => null);
    const base = window.desktopBridge?.getLocalEnvironmentBootstraps?.()?.[0]?.httpBaseUrl ?? "";
    const headers: Record<string, string> = { "Content-Type": "application/json" };
    if (token) headers.Authorization = `Bearer ${token}`;
    const response = await fetch(`${base}${path}`, {
      ...init,
      headers: { ...headers, ...(init?.headers as Record<string, string> | undefined) },
    });
    if (!response.ok) return null;
    return (await response.json()) as T;
  } catch {
    return null;
  }
}

export const localMemoriesClient = {
  async listMemories(input: { scopeKind?: string; scopeId?: string; query?: string }) {
    const params = new URLSearchParams();
    if (input.scopeKind) params.set("scopeKind", input.scopeKind);
    if (input.scopeId) params.set("scopeId", input.scopeId);
    if (input.query) params.set("query", input.query);
    const suffix = params.toString() ? `?${params.toString()}` : "";
    const remote = await apiRequest<{ memories: ReadonlyArray<MemoryItem> }>(
      `/api/memories${suffix}`,
    );
    if (remote && Array.isArray(remote.memories)) {
      writeJsonArray(MEMORIES_STORAGE_KEY, remote.memories);
      return remote;
    }
    const query = input.query?.trim().toLowerCase() ?? "";
    const items = readJsonArray<MemoryItem>(MEMORIES_STORAGE_KEY).filter((item) => {
      if (input.scopeKind && item.scopeKind !== input.scopeKind) return false;
      if (input.scopeId && item.scopeId !== input.scopeId) return false;
      if (!query) return true;
      return item.title.toLowerCase().includes(query) || item.content.toLowerCase().includes(query);
    });
    return { memories: items };
  },
  async createMemory(input: {
    scopeKind: "profile" | "project";
    scopeId: string;
    title: string;
    content: string;
    tags: ReadonlyArray<string>;
  }) {
    const remote = await apiRequest<{ memory: MemoryItem }>("/api/memories", {
      method: "POST",
      body: JSON.stringify(input),
    });
    if (remote?.memory) {
      writeJsonArray(MEMORIES_STORAGE_KEY, [
        remote.memory,
        ...readJsonArray<MemoryItem>(MEMORIES_STORAGE_KEY).filter((m) => m.id !== remote.memory.id),
      ]);
      return remote;
    }
    const now = new Date().toISOString();
    const memory: MemoryItem = {
      id: newId("mem"),
      scopeKind: input.scopeKind,
      scopeId: input.scopeId,
      title: input.title,
      content: input.content,
      tags: input.tags,
      createdAt: now,
      updatedAt: now,
    };
    writeJsonArray(MEMORIES_STORAGE_KEY, [
      memory,
      ...readJsonArray<MemoryItem>(MEMORIES_STORAGE_KEY),
    ]);
    return { memory };
  },
  async updateMemory(input: {
    id: string;
    title?: string;
    content?: string;
    tags?: ReadonlyArray<string>;
  }) {
    const remote = await apiRequest<{ memory: MemoryItem }>("/api/memories", {
      method: "PATCH",
      body: JSON.stringify(input),
    });
    if (remote?.memory) {
      writeJsonArray(
        MEMORIES_STORAGE_KEY,
        readJsonArray<MemoryItem>(MEMORIES_STORAGE_KEY).map((item) =>
          item.id === remote.memory.id ? remote.memory : item,
        ),
      );
      return remote;
    }
    const now = new Date().toISOString();
    let updated: MemoryItem | null = null;
    const next = readJsonArray<MemoryItem>(MEMORIES_STORAGE_KEY).map((item) => {
      if (item.id !== input.id) return item;
      updated = {
        ...item,
        title: input.title ?? item.title,
        content: input.content ?? item.content,
        tags: input.tags ?? item.tags,
        updatedAt: now,
      };
      return updated;
    });
    if (!updated) throw new Error(`Memory ${input.id} not found.`);
    writeJsonArray(MEMORIES_STORAGE_KEY, next);
    return { memory: updated };
  },
  async deleteMemory(input: { id: string }) {
    const remote = await apiRequest<{ deleted: boolean }>("/api/memories", {
      method: "DELETE",
      body: JSON.stringify(input),
    });
    const current = readJsonArray<MemoryItem>(MEMORIES_STORAGE_KEY);
    const next = current.filter((item) => item.id !== input.id);
    writeJsonArray(MEMORIES_STORAGE_KEY, next);
    if (remote) return remote;
    return { deleted: next.length < current.length };
  },
};

export const localChatProjectsClient = {
  async listProjects() {
    const remote = await apiRequest<{ projects: ReadonlyArray<ChatProjectItem> }>(
      "/api/chat-projects",
    );
    if (remote && Array.isArray(remote.projects)) {
      writeJsonArray(CHAT_PROJECTS_STORAGE_KEY, remote.projects);
      return remote;
    }
    return { projects: readJsonArray<ChatProjectItem>(CHAT_PROJECTS_STORAGE_KEY) };
  },
  async createProject(input: {
    name: string;
    instructions: string;
    contextFiles: ReadonlyArray<string>;
  }) {
    const remote = await apiRequest<{ project: ChatProjectItem }>("/api/chat-projects", {
      method: "POST",
      body: JSON.stringify(input),
    });
    if (remote?.project) {
      writeJsonArray(CHAT_PROJECTS_STORAGE_KEY, [
        remote.project,
        ...readJsonArray<ChatProjectItem>(CHAT_PROJECTS_STORAGE_KEY).filter(
          (p) => p.id !== remote.project.id,
        ),
      ]);
      return remote;
    }
    const now = new Date().toISOString();
    const project: ChatProjectItem = {
      id: newId("cproj"),
      name: input.name,
      instructions: input.instructions,
      contextFiles: input.contextFiles,
      createdAt: now,
      updatedAt: now,
    };
    writeJsonArray(CHAT_PROJECTS_STORAGE_KEY, [
      project,
      ...readJsonArray<ChatProjectItem>(CHAT_PROJECTS_STORAGE_KEY),
    ]);
    return { project };
  },
  async updateProject(input: {
    id: string;
    name?: string;
    instructions?: string;
    contextFiles?: ReadonlyArray<string>;
  }) {
    const remote = await apiRequest<{ project: ChatProjectItem }>("/api/chat-projects", {
      method: "PATCH",
      body: JSON.stringify(input),
    });
    if (remote?.project) {
      writeJsonArray(
        CHAT_PROJECTS_STORAGE_KEY,
        readJsonArray<ChatProjectItem>(CHAT_PROJECTS_STORAGE_KEY).map((item) =>
          item.id === remote.project.id ? remote.project : item,
        ),
      );
      return remote;
    }
    const now = new Date().toISOString();
    let updated: ChatProjectItem | null = null;
    const next = readJsonArray<ChatProjectItem>(CHAT_PROJECTS_STORAGE_KEY).map((item) => {
      if (item.id !== input.id) return item;
      updated = {
        ...item,
        name: input.name ?? item.name,
        instructions: input.instructions ?? item.instructions,
        contextFiles: input.contextFiles ?? item.contextFiles,
        updatedAt: now,
      };
      return updated;
    });
    if (!updated) throw new Error(`Chat project ${input.id} not found.`);
    writeJsonArray(CHAT_PROJECTS_STORAGE_KEY, next);
    return { project: updated };
  },
  async deleteProject(input: { id: string }) {
    const remote = await apiRequest<{ deleted: boolean }>("/api/chat-projects", {
      method: "DELETE",
      body: JSON.stringify(input),
    });
    const current = readJsonArray<ChatProjectItem>(CHAT_PROJECTS_STORAGE_KEY);
    const next = current.filter((item) => item.id !== input.id);
    writeJsonArray(CHAT_PROJECTS_STORAGE_KEY, next);
    if (remote) return remote;
    return { deleted: next.length < current.length };
  },
};

export const localSkillsStore = {
  list(): ReadonlyArray<ManagedSkillEntry> {
    return readJsonArray<ManagedSkillEntry>(SKILLS_STORAGE_KEY);
  },
  toggle(id: string, enabled: boolean): ReadonlyArray<ManagedSkillEntry> {
    const next = readJsonArray<ManagedSkillEntry>(SKILLS_STORAGE_KEY).map((skill) =>
      skill.id === id ? { ...skill, enabled } : skill,
    );
    writeJsonArray(SKILLS_STORAGE_KEY, next);
    return next;
  },
  install(name: string, source: string): ReadonlyArray<ManagedSkillEntry> {
    const entry: ManagedSkillEntry = { id: newId("skill"), name, source, enabled: true };
    const next = [entry, ...readJsonArray<ManagedSkillEntry>(SKILLS_STORAGE_KEY)];
    writeJsonArray(SKILLS_STORAGE_KEY, next);
    return next;
  },
  remove(id: string): ReadonlyArray<ManagedSkillEntry> {
    const next = readJsonArray<ManagedSkillEntry>(SKILLS_STORAGE_KEY).filter((s) => s.id !== id);
    writeJsonArray(SKILLS_STORAGE_KEY, next);
    return next;
  },
};
