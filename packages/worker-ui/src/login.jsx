// Signing in: the page asks `auth/session` whether that is needed, and how.
import { useCallback, useEffect, useState } from "react";
import { onSignedOut, request } from "./api.js";

const RETURN_TO = "graphpg-worker-return-to";

const FAILED = {
  denied: "The provider refused the sign-in.",
  expired: "That sign-in took too long, or began at another address. Try again.",
  failed: "Signing in did not work. The log of the worker has the reason.",
};

/** The reason after a failed trip to the provider (`?signin=`), taken out of the address. */
function takeFailure() {
  const url = new URL(window.location.href);
  const code = url.searchParams.get("signin");
  if (!code) return null;
  url.searchParams.delete("signin");
  window.history.replaceState(null, "", url);
  return FAILED[code] ?? FAILED.failed;
}

/** The page someone was on before they went to the provider. */
function restorePage() {
  const page = window.sessionStorage.getItem(RETURN_TO);
  window.sessionStorage.removeItem(RETURN_TO);
  if (page && !window.location.hash) window.location.replace(page);
}

export function useSession() {
  const [state, setState] = useState({ session: null, error: null });
  const load = useCallback(async () => {
    try {
      const session = await request("auth/session");
      if (session.signed_in) restorePage();
      setState({ session, error: null });
    } catch (error) {
      setState({ session: null, error: error.message });
    }
  }, []);
  useEffect(() => {
    load();
    return onSignedOut(load);
  }, [load]);
  return { ...state, reload: load };
}

export async function signOut() {
  await request("auth/logout", { method: "POST" });
  window.location.reload();
}

export function Login({ session, onDone }) {
  const [error, setError] = useState(takeFailure);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    document.title = "Sign in · graphpg worker";
  }, []);

  const submit = async (event) => {
    event.preventDefault();
    const { username, password } = Object.fromEntries(new FormData(event.currentTarget));
    setBusy(true);
    setError(null);
    try {
      await request("auth/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ username, password }),
      });
      await onDone();
    } catch (failure) {
      setError(failure.message);
      setBusy(false);
    }
  };

  return (
    <main className="login">
      <div className="login-card">
        <div className="brand">
          <img src="ui/logo.svg" alt="" width="32" height="32" />
          <span>
            graphpg <strong>worker</strong>
          </span>
        </div>
        <h1>Sign in</h1>
        {error && (
          <p className="alert" role="alert">
            {error}
          </p>
        )}
        {session.password && (
          <form onSubmit={submit}>
            <label>
              Username
              <input name="username" autoComplete="username" autoCapitalize="none" required />
            </label>
            <label>
              Password
              <input name="password" type="password" autoComplete="current-password" required />
            </label>
            <button type="submit" className="primary" disabled={busy}>
              Sign in
            </button>
          </form>
        )}
        {session.password && session.oauth && <p className="muted or">or</p>}
        {session.oauth && (
          <a
            className={session.password ? "button" : "button primary"}
            href="auth/oauth"
            onClick={() => window.sessionStorage.setItem(RETURN_TO, window.location.hash)}
          >
            Sign in with single sign-on
          </a>
        )}
        {!session.password && !session.oauth && <p>Your account may not use this board.</p>}
      </div>
    </main>
  );
}
