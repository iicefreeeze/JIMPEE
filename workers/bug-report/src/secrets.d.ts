// Runtime secrets configured via `wrangler secret put <NAME>` (never stored in wrangler.jsonc)
interface Env {
  GITHUB_TOKEN?: string;
  SHARED_APP_KEY?: string;
}
