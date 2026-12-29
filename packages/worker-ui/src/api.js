// The board's API, relative to the page.
import { useCallback, useEffect, useState } from "react";

const REFRESH_MS = 5000;

const API = "api/v1/graphpg/";

const MESSAGES = {
  401: "You are not signed in, or your session has ended. Sign in again and reload the page.",
  403: "Your account may not use this board.",
};

const signedOut = new Set();

/** Calls `listener` when the worker no longer accepts the session. */
export function onSignedOut(listener) {
  signedOut.add(listener);
  return () => signedOut.delete(listener);
}

/** Requests `path`, relative to the page. The worker wants the header on everything that acts. */
export async function request(path, options = {}) {
  let response;
  try {
    response = await fetch(path, { ...options, headers: { ...options.headers, "x-graphpg-board": "1" } });
  } catch (error) {
    if (error.name === "AbortError") throw error;
    throw new Error("The worker does not answer. Retrying…");
  }
  const body = await response.json().catch(() => null);
  if (!response.ok) {
    if (response.status === 401 && path.startsWith(API)) {
      for (const listener of signedOut) listener();
    }
    const message = body?.error ?? MESSAGES[response.status] ?? `The worker answered ${response.status}.`;
    throw Object.assign(new Error(message), { status: response.status, body });
  }
  if (body === null) throw new Error("The answer is not from the worker. Reload the page to sign in again.");
  return body;
}

/** Requests `path` of the API, with `body` as JSON if there is one. */
export function api(path, method = "GET", body = undefined, options = {}) {
  const json = body !== undefined && {
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  };
  return request(API + path, { method, ...json, ...options });
}

/** Where `path` of the API is, for a link. */
export const apiHref = (path) => API + path;

/** Runs an action such as pausing: `post("queues", name, "pause", { reason })`. */
export function post(kind, name, action, body) {
  return api(`${kind}/${encodeURIComponent(name)}/${action}`, "POST", body ?? {});
}

/** `path`, loaded once; nothing while it is null. */
export function useLoaded(path) {
  const [state, setState] = useState({ path: null, data: null, error: null });
  useEffect(() => {
    if (!path) return undefined;
    const abort = new AbortController();
    api(path, "GET", undefined, { signal: abort.signal }).then(
      (data) => setState({ path, data, error: null }),
      (error) => abort.signal.aborted || setState({ path, data: null, error }),
    );
    return () => abort.abort();
  }, [path]);
  return state.path === path ? state : { data: null, error: null };
}

/** `path`, loaded now and every few seconds while the page is visible. Keeps the last answer on errors. */
export function useApi(path) {
  const [state, setState] = useState({ path, data: null, error: null });
  const [version, setVersion] = useState(0);
  const reload = useCallback(() => setVersion((v) => v + 1), []);

  // biome-ignore lint/correctness/useExhaustiveDependencies: a new version asks for a reload
  useEffect(() => {
    const abort = new AbortController();
    let timer;
    const load = async () => {
      if (!document.hidden) {
        try {
          const data = await request(API + path, { signal: abort.signal });
          if (!abort.signal.aborted) setState({ path, data, error: null });
        } catch (error) {
          if (abort.signal.aborted) return;
          setState((last) => ({ path, data: last.path === path ? last.data : null, error: error.message }));
        }
      }
      if (!abort.signal.aborted) timer = setTimeout(load, REFRESH_MS);
    };
    const onVisible = () => {
      if (document.hidden) return;
      clearTimeout(timer);
      load();
    };
    load();
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      abort.abort();
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [path, version]);

  const current = state.path === path ? state : { data: null, error: null };
  return { data: current.data, error: current.error, reload };
}
