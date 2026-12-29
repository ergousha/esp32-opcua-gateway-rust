export interface LocalAppConfig {
  mode: "local";
  apiUrl: string;
}

export interface AwsAppConfig {
  mode: "aws";
  region: string;
  userPoolId: string;
  userPoolEndpoint: string;
  clientId: string;
  authOrigin: string;
  identityPoolId: string;
  apiUrl: string;
}

export type AppConfig = LocalAppConfig | AwsAppConfig;

export function parseConfig(raw: unknown): AppConfig {
  if (typeof raw !== "object" || raw === null) {
    throw new Error("config.json is not an object");
  }
  const c = raw as Record<string, unknown>;
  if (c.mode === "local") {
    const apiUrl = typeof c.apiUrl === "string" ? c.apiUrl.replace(/\/+$/, "") : "";
    return { mode: "local", apiUrl };
  }
  if (c.mode === "aws") {
    for (const k of ["region", "userPoolId", "userPoolEndpoint", "clientId", "authOrigin", "identityPoolId", "apiUrl"] as const) {
      if (typeof c[k] !== "string" || c[k] === "") {
        throw new Error(`config.json: ${k} is required in aws mode`);
      }
    }
    for (const k of ["authOrigin", "apiUrl"] as const) {
      if (!(c[k] as string).startsWith("https://")) {
        throw new Error(`config.json: ${k} must start with https://`);
      }
    }
    return {
      mode: "aws",
      region: c.region as string,
      userPoolId: c.userPoolId as string,
      userPoolEndpoint: c.userPoolEndpoint as string,
      clientId: c.clientId as string,
      authOrigin: (c.authOrigin as string).replace(/\/+$/, ""),
      identityPoolId: c.identityPoolId as string,
      apiUrl: (c.apiUrl as string).replace(/\/+$/, ""),
    };
  }
  throw new Error(`config.json: unsupported mode ${String(c.mode)}`);
}

export async function loadConfig(): Promise<AppConfig> {
  const res = await fetch("/config.json", { cache: "no-cache", credentials: "omit" });
  if (!res.ok) {
    throw new Error(`config.json: HTTP ${res.status}`);
  }
  return parseConfig(await res.json());
}
