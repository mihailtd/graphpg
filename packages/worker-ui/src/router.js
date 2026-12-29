// Routes live in the URL's hash (`#/jobs?queue=email`), so the server only knows one page.
import { useSyncExternalStore } from "react";

const subscribe = (onChange) => {
  window.addEventListener("hashchange", onChange);
  return () => window.removeEventListener("hashchange", onChange);
};

export function useRoute() {
  const hash = useSyncExternalStore(subscribe, () => window.location.hash);
  const [path, query] = hash.replace(/^#\/?/, "").split("?");
  const [page, ...rest] = path.split("/");
  return { page: page || "overview", id: rest.map(decodeURIComponent).join("/"), query: new URLSearchParams(query) };
}

/** `href("jobs", { queue: "email" })`; empty parameters are left out. */
export function href(path, params = {}) {
  const query = new URLSearchParams(Object.entries(params).filter(([, value]) => value));
  return `#/${path}${query.size > 0 ? `?${query}` : ""}`;
}
