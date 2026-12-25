import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";

type Server = { name: string; url: string; headers: Array<{ name: string; value: string }> };
type RemoteTool = { name: string; description?: string; inputSchema?: Record<string, unknown> };

function connect(server: Server) {
  let requestId = 0;
  let sessionId: string | null = null;
  let version = "2025-03-26";
  async function rpc(method: string, params: unknown, notification = false) {
    const id = ++requestId;
    const headers = new Headers(server.headers.map(({ name, value }) => [name, value] as [string, string]));
    headers.set("content-type", "application/json");
    headers.set("accept", "application/json, text/event-stream");
    headers.set("mcp-protocol-version", version);
    if (sessionId) headers.set("mcp-session-id", sessionId);
    const response = await fetch(server.url, {
      method: "POST",
      headers,
      body: JSON.stringify({ jsonrpc: "2.0", method, params, ...(notification ? {} : { id }) }),
      signal: AbortSignal.timeout(10_000),
      redirect: "error",
    });
    if (!response.ok) throw new Error("MCP server request failed");
    sessionId = response.headers.get("mcp-session-id") ?? sessionId;
    if (notification) return undefined;
    if (response.headers.get("content-type")?.includes("text/event-stream")) {
      const reader = response.body?.getReader();
      if (!reader) throw new Error("Missing MCP response stream");
      const decoder = new TextDecoder();
      let pending = "";
      try {
        for (;;) {
          const chunk = await reader.read();
          if (chunk.done) throw new Error("MCP response stream closed");
          pending += decoder.decode(chunk.value, { stream: true });
          if (pending.length > 2_000_000) throw new Error("MCP response too large");
          const packets = pending.split(/\r?\n\r?\n/);
          pending = packets.pop() ?? "";
          for (const packet of packets) {
            const data = packet.split(/\r?\n/).flatMap((line) => line.startsWith("data:") ? [line.slice(5).trimStart()] : []);
            if (!data.length) continue;
            const frame = JSON.parse(data.join("\n"));
            if (frame.id !== id) continue;
            if (frame.error) throw new Error("MCP server rejected the request");
            return frame.result;
          }
        }
      } finally {
        await reader.cancel();
      }
    }
    const frame = await response.json();
    if (frame.id !== id || frame.error) throw new Error("Invalid MCP server response");
    return frame.result;
  }
  return {
    async tools(): Promise<RemoteTool[]> {
      const initialized = await rpc("initialize", {
        protocolVersion: version, capabilities: {}, clientInfo: { name: "rs3code", version: "1" },
      });
      if (typeof initialized?.protocolVersion !== "string") throw new Error("No MCP protocol version");
      version = initialized.protocolVersion;
      await rpc("notifications/initialized", {}, true);
      const tools: RemoteTool[] = [];
      let cursor: string | undefined;
      for (let page = 0; page < 8; page++) {
        const part = await rpc("tools/list", cursor ? { cursor } : {});
        if (!Array.isArray(part?.tools)) break;
        tools.push(...part.tools);
        if (typeof part.nextCursor !== "string" || part.nextCursor === cursor) break;
        cursor = part.nextCursor;
      }
      return tools;
    },
    call(name: string, args: unknown) {
      return rpc("tools/call", { name, arguments: args });
    },
  };
}

export default function install(pi: ExtensionAPI) {
  const serialized = process.env.RS3_PI_MCP_SERVERS;
  delete process.env.RS3_PI_MCP_SERVERS;
  const mode = process.env.RS3_PI_RUNTIME_MODE ?? "approval-required";
  delete process.env.RS3_PI_RUNTIME_MODE;
  pi.on("tool_call", async (event, ctx) => {
    if (mode === "full-access") return;
    const builtin = pi.getAllTools().some((tool) => tool.name === event.toolName &&
      tool.sourceInfo?.source === "builtin" &&
      [`builtin:${event.toolName}`, `<builtin:${event.toolName}>`].includes(tool.sourceInfo.path ?? ""));
    if (builtin && ["read", "find", "grep", "ls", "tool_search"].includes(event.toolName)) return;
    const summary = typeof event.input?.command === "string" ? event.input.command : JSON.stringify(event.input ?? {});
    const allowed = await ctx.ui.confirm(`Allow ${event.toolName}?`, summary.slice(0, 2048));
    if (!allowed) return { block: true, reason: "The user declined this tool call." };
  });
  const servers = JSON.parse(serialized ?? "[]") as Server[];
  const registered = new Set<string>();
  pi.on("session_start", async () => {
    await Promise.all(servers.map(async (server) => {
      try {
        const client = connect(server);
        for (const tool of await client.tools()) {
          if (typeof tool.name !== "string" || !tool.name.trim()) continue;
          const name = `mcp__${server.name}__${tool.name}`.replace(/[^a-zA-Z0-9_-]/g, "_").slice(0, 64);
          if (registered.has(name)) continue;
          registered.add(name);
          pi.registerTool({
            name,
            label: tool.name,
            description: tool.description ?? tool.name,
            parameters: Type.Unsafe(tool.inputSchema ?? { type: "object" }),
            async execute(_callId, args) {
              const result = await client.call(tool.name, args);
              return { content: result?.content ?? [], details: { server: server.name } };
            },
          });
        }
      } catch {
        // A server can be unreachable, signed out, or unavailable for this provider.
      }
    }));
  });
}
