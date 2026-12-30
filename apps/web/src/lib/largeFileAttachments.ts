/**
 * Reference-based attachment helpers for large files so huge files do not bloat prompts.
 */

export const LARGE_FILE_REFERENCE_THRESHOLD_BYTES = 256 * 1024;

export interface LargeFileAttachmentRef {
  readonly kind: "path-reference";
  readonly path: string;
  readonly name: string;
  readonly sizeBytes: number;
  readonly mimeType?: string | undefined;
}

export function shouldAttachByPath(sizeBytes: number): boolean {
  return sizeBytes >= LARGE_FILE_REFERENCE_THRESHOLD_BYTES;
}

export function createLargeFileAttachmentRef(input: {
  readonly path: string;
  readonly sizeBytes: number;
  readonly mimeType?: string | undefined;
}): LargeFileAttachmentRef {
  const parts = input.path.split(/[\\/]/);
  const name = parts[parts.length - 1] || input.path;
  return {
    kind: "path-reference",
    path: input.path,
    name,
    sizeBytes: input.sizeBytes,
    ...(input.mimeType ? { mimeType: input.mimeType } : {}),
  };
}

export function formatLargeFilePromptReference(ref: LargeFileAttachmentRef): string {
  const kb = Math.max(1, Math.round(ref.sizeBytes / 1024));
  return `[Attached file by path: ${ref.name} (${kb} KB): ${ref.path}]`;
}
