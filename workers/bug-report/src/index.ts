import {
  MAX_BODY_BYTES,
  PayloadTooLargeError,
  ValidationError,
  formatIssueBody,
  formatIssueTitle,
  isValidGitHubRepoSlug,
  parseIssueLabels,
  readBoundedText,
  validateBugReportPayload,
} from "./validation.ts";

const EXPECTED_CLIENT_HEADER = "jimpee-desktop";

function jsonResponse(body: unknown, status: number): Response {
  return Response.json(body, {
    status,
    headers: {
      "Cache-Control": "no-store",
      "X-Content-Type-Options": "nosniff",
    },
  });
}

async function verifySharedKey(
  provided: string,
  expected: string,
): Promise<boolean> {
  const encoder = new TextEncoder();
  const [providedHash, expectedHash] = await Promise.all([
    crypto.subtle.digest("SHA-256", encoder.encode(provided)),
    crypto.subtle.digest("SHA-256", encoder.encode(expected)),
  ]);
  return crypto.subtle.timingSafeEqual(providedHash, expectedHash);
}

interface GitHubIssueResponse {
  number?: number;
  html_url?: string;
}

export async function handleRequest(
  request: Request,
  env: Env,
): Promise<Response> {
  const url = new URL(request.url);

  if (request.method === "GET" && url.pathname === "/health") {
    return jsonResponse(
      {
        ok: true,
        service: "jimpee-bug-report",
        configured: Boolean(env.GITHUB_TOKEN && env.GITHUB_REPO),
      },
      200,
    );
  }

  if (url.pathname !== "/report") {
    return jsonResponse({ ok: false, error: "Not found." }, 404);
  }

  if (request.method !== "POST") {
    return jsonResponse({ ok: false, error: "Method not allowed." }, 405);
  }

  const clientHeader = request.headers.get("X-Jimpee-Client")?.trim() ?? "";
  if (clientHeader !== EXPECTED_CLIENT_HEADER) {
    return jsonResponse({ ok: false, error: "Unsupported client." }, 403);
  }

  if (env.SHARED_APP_KEY && env.SHARED_APP_KEY.length > 0) {
    const providedKey = request.headers.get("X-Jimpee-Key") ?? "";
    const valid = await verifySharedKey(providedKey, env.SHARED_APP_KEY);
    if (!valid) {
      return jsonResponse({ ok: false, error: "Unauthorized client." }, 401);
    }
  }

  const contentType =
    request.headers.get("Content-Type")?.toLowerCase() ?? "";
  if (!contentType.startsWith("application/json")) {
    return jsonResponse(
      { ok: false, error: "Content-Type must be application/json." },
      415,
    );
  }

  const contentLengthHeader = request.headers.get("Content-Length");
  if (contentLengthHeader !== null) {
    const declared = Number(contentLengthHeader);
    if (Number.isFinite(declared) && declared > MAX_BODY_BYTES) {
      return jsonResponse(
        { ok: false, error: "Bug report payload is too large." },
        413,
      );
    }
  }

  // Enforce per-IP and global rate limits before touching GitHub API
  const clientIp =
    request.headers.get("CF-Connecting-IP")?.trim() || "unknown";
  const [ipLimit, globalLimit] = await Promise.all([
    env.REPORT_IP_LIMITER.limit({ key: `ip:${clientIp}` }),
    env.REPORT_GLOBAL_LIMITER.limit({ key: "global" }),
  ]);

  if (!ipLimit.success || !globalLimit.success) {
    console.log(
      JSON.stringify({
        message: "bug_report_rate_limited",
        scope: !ipLimit.success ? "ip" : "global",
      }),
    );
    return jsonResponse(
      {
        ok: false,
        error:
          "Too many bug reports sent recently. Please wait a minute and try again.",
      },
      429,
    );
  }

  // Stream-read body with strict byte cap
  let rawJsonText: string;
  try {
    rawJsonText = await readBoundedText(request.body, MAX_BODY_BYTES);
  } catch (err) {
    if (err instanceof PayloadTooLargeError) {
      return jsonResponse(
        { ok: false, error: "Bug report payload is too large." },
        413,
      );
    }
    if (err instanceof ValidationError) {
      return jsonResponse({ ok: false, error: err.message }, 400);
    }
    throw err;
  }

  let parsedBody: unknown;
  try {
    parsedBody = JSON.parse(rawJsonText);
  } catch {
    return jsonResponse({ ok: false, error: "Invalid JSON payload." }, 400);
  }

  let report;
  try {
    report = validateBugReportPayload(parsedBody);
  } catch (err) {
    if (err instanceof ValidationError) {
      return jsonResponse({ ok: false, error: err.message }, 400);
    }
    throw err;
  }

  // Honeypot triggered: pretend accepted without creating an issue
  if (report.honeypotTriggered) {
    console.log(JSON.stringify({ message: "bug_report_honeypot_dropped" }));
    return jsonResponse({ ok: true, issue_number: null, issue_url: null }, 202);
  }

  const repo = (env.GITHUB_REPO || "").trim();
  const token = (env.GITHUB_TOKEN || "").trim();
  if (!token || !isValidGitHubRepoSlug(repo)) {
    console.error(
      JSON.stringify({
        message: "bug_report_worker_misconfigured",
        hasToken: Boolean(token),
        validRepo: isValidGitHubRepoSlug(repo),
      }),
    );
    return jsonResponse(
      {
        ok: false,
        error: "Bug report relay is not configured on the server yet.",
      },
      503,
    );
  }

  const issueTitle = formatIssueTitle(report);
  const issueBody = formatIssueBody(report);
  const labels = parseIssueLabels(env.ISSUE_LABELS);

  const ghResp = await fetch(`https://api.github.com/repos/${repo}/issues`, {
    method: "POST",
    headers: {
      Authorization: `Bearer ${token}`,
      Accept: "application/vnd.github+json",
      "X-GitHub-Api-Version": "2022-11-28",
      "Content-Type": "application/json",
      "User-Agent": "JIMPEE-Bug-Report-Relay/1.0",
    },
    body: JSON.stringify({
      title: issueTitle,
      body: issueBody,
      labels,
    }),
    signal: AbortSignal.timeout(10_000),
  });

  if (!ghResp.ok) {
    // Drain bounded error snippet for diagnostics without leaking tokens
    const errText = await readBoundedText(ghResp.body, 2048).catch(() => "");
    console.error(
      JSON.stringify({
        message: "github_issue_create_failed",
        githubStatus: ghResp.status,
        category: report.category,
        appVersion: report.appVersion,
        detail: errText.slice(0, 300),
      }),
    );
    return jsonResponse(
      {
        ok: false,
        error:
          "GitHub rejected the report temporarily. Please try again later or copy the report.",
      },
      502,
    );
  }

  const ghDataText = await readBoundedText(ghResp.body, 64 * 1024);
  const ghData = JSON.parse(ghDataText) as GitHubIssueResponse;
  const issueNumber =
    typeof ghData.number === "number" ? ghData.number : null;
  const issueUrl =
    typeof ghData.html_url === "string" &&
    ghData.html_url.startsWith(`https://github.com/${repo}/issues/`)
      ? ghData.html_url
      : null;

  console.log(
    JSON.stringify({
      message: "bug_report_created",
      issueNumber,
      category: report.category,
      appVersion: report.appVersion,
      hasDiagnostics: Boolean(report.diagnosticsMarkdown),
    }),
  );

  return jsonResponse(
    {
      ok: true,
      issue_number: issueNumber,
      issue_url: issueUrl,
    },
    201,
  );
}

export default {
  async fetch(
    request: Request,
    env: Env,
    _ctx: ExecutionContext,
  ): Promise<Response> {
    try {
      return await handleRequest(request, env);
    } catch (error) {
      console.error(
        JSON.stringify({
          message: "bug_report_unhandled_error",
          error: error instanceof Error ? error.message : String(error),
        }),
      );
      return jsonResponse(
        { ok: false, error: "Internal server error." },
        500,
      );
    }
  },
} satisfies ExportedHandler<Env>;
