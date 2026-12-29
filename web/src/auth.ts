import { InMemoryWebStorage, type User, UserManager, WebStorageStateStore } from "oidc-client-ts";
import type { AwsAppConfig } from "./config";

export type Role = "owner" | "viewer" | "none";

export function createUserManager(cfg: AwsAppConfig): UserManager {
  const home = `${window.location.origin}/`;
  const issuer = `https://${cfg.userPoolEndpoint}`;
  return new UserManager({
    authority: issuer,
    metadata: {
      issuer,
      authorization_endpoint: `${cfg.authOrigin}/oauth2/authorize`,
      token_endpoint: `${cfg.authOrigin}/oauth2/token`,
      revocation_endpoint: `${cfg.authOrigin}/oauth2/revoke`,
      userinfo_endpoint: `${cfg.authOrigin}/oauth2/userInfo`,
    },
    client_id: cfg.clientId,
    redirect_uri: home,
    post_logout_redirect_uri: home,
    response_type: "code",
    scope: "openid",
    loadUserInfo: false,
    monitorSession: false,
    automaticSilentRenew: true,
    revokeTokenTypes: ["refresh_token"],
    userStore: new WebStorageStateStore({ store: new InMemoryWebStorage() }),
    stateStore: new WebStorageStateStore({ store: window.sessionStorage }),
  });
}

export function isAuthCallback(search: string): boolean {
  const q = new URLSearchParams(search);
  return q.has("state") && (q.has("code") || q.has("error"));
}

export function userRole(user: User): Role {
  const groups = user.profile["cognito:groups"];
  const list = Array.isArray(groups) ? groups : [];
  if (list.includes("owner")) return "owner";
  if (list.includes("viewer")) return "viewer";
  return "none";
}

export function userName(user: User): string {
  const u = user.profile["cognito:username"];
  return typeof u === "string" ? u : "?";
}

export async function signOutAws(um: UserManager, cfg: AwsAppConfig): Promise<void> {
  try {
    await um.revokeTokens(["refresh_token"]);
  } catch {
    // Already revoked or expired.
  }
  await um.removeUser();
  const q = new URLSearchParams({
    client_id: cfg.clientId,
    logout_uri: `${window.location.origin}/`,
  });
  window.location.assign(`${cfg.authOrigin}/logout?${q.toString()}`);
}
