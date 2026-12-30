/**
 * Export or copy a thread conversation as clean Markdown (Fase 5 / PR #44837).
 */

export interface ExportableThreadMessage {
  readonly role: string;
  readonly text: string;
  readonly createdAt?: string | null;
}

export interface ExportThreadMarkdownOptions {
  readonly title?: string | null;
  readonly messages: ReadonlyArray<ExportableThreadMessage>;
}

function roleHeading(role: string): string {
  switch (role) {
    case "user":
      return "User";
    case "assistant":
      return "Assistant";
    case "system":
      return "System";
    default:
      return role.charAt(0).toUpperCase() + role.slice(1);
  }
}

export function formatThreadAsMarkdown(options: ExportThreadMarkdownOptions): string {
  const sections: string[] = [];
  const title = options.title?.trim();
  if (title) {
    sections.push(`# ${title}`);
  }
  for (const message of options.messages) {
    const body = message.text.trim();
    if (body.length === 0) {
      continue;
    }
    const timestamp = message.createdAt?.trim();
    const heading = timestamp
      ? `## ${roleHeading(message.role)} (${timestamp})`
      : `## ${roleHeading(message.role)}`;
    sections.push(`${heading}\n\n${body}`);
  }
  return sections.join("\n\n---\n\n");
}
