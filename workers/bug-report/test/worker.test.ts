import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { handleRequest } from "../src/index.ts";
import {
  formatIssueBody,
  formatIssueTitle,
  neutralizeGitHubMentions,
  readBoundedText,
  validateBugReportPayload,
} from "../src/validation.ts";

function streamFromString(text: string): ReadableStream<Uint8Array> {
  const bytes = new TextEncoder().encode(text);
  return new ReadableStream({
    start(controller) {
      controller.enqueue(bytes);
      controller.close();
    },
  });
}

function makeEnv(overrides: Partial<Env> = {}): Env {
  return {
    GITHUB_REPO: "iicefreeeze/JIMPEE",
    ISSUE_LABELS: "bug,in-app-report",
    GITHUB_TOKEN: "ghp_test_token_value",
    REPORT_IP_LIMITER: {
      async limit() {
        return { success: true };
      },
    },
    REPORT_GLOBAL_LIMITER: {
      async limit() {
        return { success: true };
      },
    },
    ...overrides,
  };
}

describe("validation helpers", () => {
  it("neutralizes @mentions outside code while keeping emails intact", () => {
    const text =
      "Ping @octocat and @org/team, email test@example.com, inline `@kept`.\n```\n@inside-code\n```\nAfter @someone";
    const out = neutralizeGitHubMentions(text);
    assert.ok(out.includes("`@octocat`"));
    assert.ok(out.includes("`@org/team`"));
    assert.ok(out.includes("test@example.com"));
    assert.ok(!out.includes("`@example.com`"));
    assert.ok(out.includes("`@kept`"));
    assert.ok(out.includes("\n@inside-code\n"));
    assert.ok(out.includes("After `@someone`"));
  });

  it("enforces streaming byte cap in readBoundedText", async () => {
    const ok = await readBoundedText(streamFromString("hello"), 10);
    assert.equal(ok, "hello");

    await assert.rejects(
      () => readBoundedText(streamFromString("x".repeat(64)), 16),
      /exceeds maximum size/,
    );
  });

  it("validates payload fields and formats clean Markdown", () => {
    const report = validateBugReportPayload({
      category: "Mic / AI Noise",
      title: "Gate cuts out on Discord",
      description: "When speaking quietly, the noise gate closes mid-sentence.",
      steps: "1. Enable AI NC\n2. Speak quietly",
      contact: "discord: alice#1234",
      app_version: "0.2.1",
      diagnostics_markdown: "### System & Audio Diagnostics\n- **JIMPEE:** v0.2.1",
      website: "",
    });
    assert.equal(report.honeypotTriggered, false);
    assert.equal(formatIssueTitle(report), "[Mic / AI Noise] Gate cuts out on Discord");
    const body = formatIssueBody(report);
    assert.ok(body.includes("JIMPEE v0.2.1"));
    assert.ok(body.includes("no GitHub login required"));
    assert.ok(body.includes("### Reporter Contact (optional)"));
    assert.ok(body.includes("### System & Audio Diagnostics"));
  });

  it("flags honeypot payloads cleanly", () => {
    const report = validateBugReportPayload({
      category: "Other",
      description: "Spam bot payload",
      website: "https://spam.example",
    });
    assert.equal(report.honeypotTriggered, true);
  });
});

describe("worker handleRequest", () => {
  it("returns 200 on GET /health", async () => {
    const res = await handleRequest(
      new Request("https://bugs.example/health", { method: "GET" }),
      makeEnv(),
    );
    assert.equal(res.status, 200);
    const data = (await res.json()) as { ok: boolean; configured: boolean };
    assert.equal(data.ok, true);
    assert.equal(data.configured, true);
  });

  it("rejects missing X-Jimpee-Client header with 403", async () => {
    const res = await handleRequest(
      new Request("https://bugs.example/report", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({}),
      }),
      makeEnv(),
    );
    assert.equal(res.status, 403);
  });

  it("returns 429 when per-IP rate limit is exceeded", async () => {
    const env = makeEnv({
      REPORT_IP_LIMITER: {
        async limit() {
          return { success: false };
        },
      },
    });
    const res = await handleRequest(
      new Request("https://bugs.example/report", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "X-Jimpee-Client": "jimpee-desktop",
        },
        body: JSON.stringify({
          category: "Clips",
          description: "Recording freezes after saving a clip.",
        }),
      }),
      env,
    );
    assert.equal(res.status, 429);
  });

  it("creates a GitHub issue on valid submission without user auth", async () => {
    const originalFetch = globalThis.fetch;
    let capturedUrl = "";
    let capturedAuth = "";
    let capturedBody = "";

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      capturedUrl = String(input);
      const headers = new Headers(init?.headers);
      capturedAuth = headers.get("Authorization") ?? "";
      capturedBody = String(init?.body ?? "");
      return Response.json(
        {
          number: 42,
          html_url: "https://github.com/iicefreeeze/JIMPEE/issues/42",
        },
        { status: 201 },
      );
    }) as typeof fetch;

    try {
      const res = await handleRequest(
        new Request("https://bugs.example/report", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "X-Jimpee-Client": "jimpee-desktop",
          },
          body: JSON.stringify({
            category: "Audio / Mixer",
            title: "Volume slider resets",
            description: "The CHAT volume slider resets to 100% after reboot.",
            steps: "1. Lower CHAT to 50%\n2. Restart Windows",
            app_version: "0.2.1",
            website: "",
          }),
        }),
        makeEnv(),
      );

      assert.equal(res.status, 201);
      const data = (await res.json()) as {
        ok: boolean;
        issue_number: number;
        issue_url: string;
      };
      assert.equal(data.ok, true);
      assert.equal(data.issue_number, 42);
      assert.equal(
        data.issue_url,
        "https://github.com/iicefreeeze/JIMPEE/issues/42",
      );
      assert.equal(
        capturedUrl,
        "https://api.github.com/repos/iicefreeeze/JIMPEE/issues",
      );
      assert.equal(capturedAuth, "Bearer ghp_test_token_value");
      const sent = JSON.parse(capturedBody) as {
        title: string;
        labels: string[];
      };
      assert.equal(sent.title, "[Audio / Mixer] Volume slider resets");
      assert.deepEqual(sent.labels, ["bug", "in-app-report"]);
    } finally {
      globalThis.fetch = originalFetch;
    }
  });
});
