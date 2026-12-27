export const MAX_BODY_BYTES = 32 * 1024; // 32 KiB hard streaming cap
export const MAX_TITLE_LEN = 160;
export const MIN_DESCRIPTION_LEN = 10;
export const MAX_DESCRIPTION_LEN = 4000;
export const MAX_STEPS_LEN = 2000;
export const MAX_CONTACT_LEN = 120;
export const MAX_DIAGNOSTICS_LEN = 20000;
export const MAX_VERSION_LEN = 32;

export const ALLOWED_CATEGORIES = [
  "Audio / Mixer",
  "Mic / AI Noise",
  "Soundboard",
  "Clips",
  "Crash / Freeze",
  "Other",
] as const;

export type BugCategory = (typeof ALLOWED_CATEGORIES)[number];

export interface ValidatedBugReport {
  category: BugCategory;
  title: string;
  description: string;
  steps: string;
  contact: string;
  appVersion: string;
  diagnosticsMarkdown: string | null;
  honeypotTriggered: boolean;
}

export class PayloadTooLargeError extends Error {
  constructor(limitBytes: number) {
    super(`Payload exceeds maximum size of ${limitBytes} bytes.`);
    this.name = "PayloadTooLargeError";
  }
}

export class ValidationError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ValidationError";
  }
}

/**
 * Streams a ReadableStream with a strict byte budget so unbounded payloads
 * never exhaust Worker memory.
 */
export async function readBoundedText(
  body: ReadableStream<Uint8Array> | null,
  maxBytes: number = MAX_BODY_BYTES,
): Promise<string> {
  if (!body) {
    throw new ValidationError("Request body is required.");
  }

  const reader = body.getReader();
  const chunks: Uint8Array[] = [];
  let totalBytes = 0;

  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value || value.byteLength === 0) continue;

      totalBytes += value.byteLength;
      if (totalBytes > maxBytes) {
        await reader.cancel("payload_too_large").catch(() => {});
        throw new PayloadTooLargeError(maxBytes);
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }

  const combined = new Uint8Array(totalBytes);
  let offset = 0;
  for (const chunk of chunks) {
    combined.set(chunk, offset);
    offset += chunk.byteLength;
  }

  return new TextDecoder("utf-8", { fatal: false }).decode(combined);
}

function asTrimmedString(value: unknown, field: string, maxLen: number): string {
  if (value === undefined || value === null) return "";
  if (typeof value !== "string") {
    throw new ValidationError(`Field '${field}' must be a string.`);
  }
  const normalized = value.replace(/\r\n/g, "\n").trim();
  if (normalized.length > maxLen) {
    throw new ValidationError(
      `Field '${field}' exceeds maximum length (${maxLen} chars).`,
    );
  }
  return normalized;
}

export function isValidGitHubRepoSlug(repo: string): boolean {
  const parts = repo.split("/");
  if (parts.length !== 2) return false;
  const [owner, name] = parts;
  const re = /^[A-Za-z0-9][A-Za-z0-9._-]{0,99}$/;
  return (
    re.test(owner) &&
    re.test(name) &&
    !owner.includes("..") &&
    !name.includes("..")
  );
}

export function validateBugReportPayload(raw: unknown): ValidatedBugReport {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    throw new ValidationError("Request body must be a JSON object.");
  }
  const obj = raw as Record<string, unknown>;

  // Honeypot field: real JIMPEE clients always send "" (empty string)
  const website =
    typeof obj.website === "string" ? obj.website.trim() : "";
  if (website.length > 0) {
    return {
      category: "Other",
      title: "",
      description: "",
      steps: "",
      contact: "",
      appVersion: "unknown",
      diagnosticsMarkdown: null,
      honeypotTriggered: true,
    };
  }

  const categoryRaw = asTrimmedString(obj.category, "category", 64);
  if (
    !ALLOWED_CATEGORIES.includes(categoryRaw as BugCategory)
  ) {
    throw new ValidationError("Invalid bug category.");
  }
  const category = categoryRaw as BugCategory;

  const title = asTrimmedString(obj.title, "title", MAX_TITLE_LEN)
    .replace(/\s+/g, " ")
    .trim();

  const description = asTrimmedString(
    obj.description,
    "description",
    MAX_DESCRIPTION_LEN,
  );
  if (description.length < MIN_DESCRIPTION_LEN) {
    throw new ValidationError(
      `Please enter at least ${MIN_DESCRIPTION_LEN} characters describing the bug.`,
    );
  }

  const steps = asTrimmedString(obj.steps, "steps", MAX_STEPS_LEN);
  const contact = asTrimmedString(obj.contact, "contact", MAX_CONTACT_LEN)
    .replace(/\s+/g, " ")
    .trim();

  const appVersionRaw = asTrimmedString(
    obj.app_version,
    "app_version",
    MAX_VERSION_LEN,
  );
  const appVersion = /^v?\d+\.\d+\.\d+(?:[-+][A-Za-z0-9._-]+)?$/.test(
    appVersionRaw,
  )
    ? appVersionRaw.replace(/^v/i, "")
    : "unknown";

  let diagnosticsMarkdown: string | null = null;
  if (
    obj.diagnostics_markdown !== undefined &&
    obj.diagnostics_markdown !== null
  ) {
    const diag = asTrimmedString(
      obj.diagnostics_markdown,
      "diagnostics_markdown",
      MAX_DIAGNOSTICS_LEN,
    );
    if (diag.length > 0) {
      diagnosticsMarkdown = diag;
    }
  }

  return {
    category,
    title,
    description,
    steps,
    contact,
    appVersion,
    diagnosticsMarkdown,
    honeypotTriggered: false,
  };
}

/**
 * Neutralizes GitHub `@mentions` outside fenced code blocks and inline code spans
 * so anonymous bug reports cannot mass-ping arbitrary GitHub users, while preserving
 * email addresses (e.g. `user@example.com`).
 */
export function neutralizeGitHubMentions(input: string): string {
  const lines = input.split("\n");
  let inFence = false;

  return lines
    .map((line) => {
      if (line.trimStart().startsWith("```")) {
        inFence = !inFence;
        return line;
      }
      if (inFence) {
        return line;
      }
      // Split by inline code spans so we don't double-wrap mentions already in backticks
      const segments = line.split("`");
      for (let i = 0; i < segments.length; i += 2) {
        segments[i] = segments[i].replace(
          /(^|[^A-Za-z0-9._%+-])@([A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?(?:\/[A-Za-z0-9_-]+)?)/g,
          "$1`@$2`",
        );
      }
      return segments.join("`");
    })
    .join("\n");
}

function escapeHtmlComments(input: string): string {
  return input.replace(/<!--/g, "&lt;!--").replace(/-->/g, "--&gt;");
}

function balanceCodeFences(input: string): string {
  const fenceCount = (input.match(/```/g) ?? []).length;
  if (fenceCount % 2 === 1) {
    return `${input}\n\`\`\``;
  }
  return input;
}

export function formatIssueTitle(report: ValidatedBugReport): string {
  const cleanTitle = report.title.trim();
  if (!cleanTitle) {
    return `[${report.category}] In-app bug report (v${report.appVersion})`;
  }
  if (cleanTitle.startsWith("[")) {
    return cleanTitle.slice(0, 180);
  }
  return `[${report.category}] ${cleanTitle}`.slice(0, 180);
}

export function formatIssueBody(report: ValidatedBugReport): string {
  const sections: string[] = [];

  sections.push(
    `> Submitted anonymously via **JIMPEE v${report.appVersion}** in-app bug reporter (no GitHub login required).`,
  );

  sections.push(`### Category\n${report.category}`);

  const safeDesc = balanceCodeFences(
    escapeHtmlComments(neutralizeGitHubMentions(report.description)),
  );
  sections.push(`### Description\n${safeDesc}`);

  if (report.steps.length > 0) {
    const safeSteps = balanceCodeFences(
      escapeHtmlComments(neutralizeGitHubMentions(report.steps)),
    );
    sections.push(`### Steps to Reproduce\n${safeSteps}`);
  }

  if (report.contact.length > 0) {
    const safeContact = escapeHtmlComments(
      neutralizeGitHubMentions(report.contact),
    );
    sections.push(`### Reporter Contact (optional)\n${safeContact}`);
  }

  if (report.diagnosticsMarkdown) {
    const safeDiag = balanceCodeFences(
      escapeHtmlComments(neutralizeGitHubMentions(report.diagnosticsMarkdown)),
    );
    sections.push(safeDiag);
  }

  return `${sections.join("\n\n")}\n`;
}

export function parseIssueLabels(raw: string | undefined): string[] {
  const parsed = (raw ?? "bug,in-app-report")
    .split(",")
    .map((s) => s.trim())
    .filter((s) => s.length > 0 && s.length <= 50);
  return parsed.length > 0 ? parsed.slice(0, 5) : ["bug"];
}
