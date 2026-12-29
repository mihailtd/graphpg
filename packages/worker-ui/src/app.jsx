import { useEffect } from "react";
import { createRoot } from "react-dom/client";
import { useApi } from "./api.js";
import { Login, signOut, useSession } from "./login.jsx";
import { JobDetail, Jobs, Logs, Overview, Queues, Schedules, Targets, Workers } from "./pages.jsx";
import { useRoute } from "./router.js";
import "./style.css";

const PAGES = {
  overview: ["Overview", Overview],
  queues: ["Queues", Queues],
  jobs: ["Jobs", Jobs],
  schedules: ["Schedules", Schedules],
  targets: ["Targets", Targets],
  workers: ["Workers", Workers],
  logs: ["Live log", Logs],
};

const SOON = ["Stepped", "Complex"];

function Sidebar({ current, user }) {
  const { data } = useApi("overview");
  return (
    <aside>
      <a className="brand" href="#/">
        <img src="ui/logo.svg" alt="" width="28" height="28" />
        <span>
          graphpg <strong>worker</strong>
        </span>
      </a>
      <nav aria-label="Pages">
        {Object.entries(PAGES).map(([page, [label]]) => (
          <a key={page} href={`#/${page}`} aria-current={page === current ? "page" : undefined}>
            {label}
          </a>
        ))}
        <h2>Workflows</h2>
        {SOON.map((label) => (
          <span key={label} className="soon">
            {label} <span className="badge neutral">Soon</span>
          </span>
        ))}
      </nav>
      {user && (
        <div className="user">
          <span className="muted" title={user}>
            {user}
          </span>
          <button type="button" onClick={signOut}>
            Sign out
          </button>
        </div>
      )}
      {data && <footer className="muted">Version {data.version}</footer>}
    </aside>
  );
}

function App() {
  const { session, error, reload } = useSession();
  if (error) {
    return (
      <main className="login">
        <div className="login-card">
          <p className="alert" role="alert">
            {error}
          </p>
          <button type="button" onClick={reload}>
            Try again
          </button>
        </div>
      </main>
    );
  }
  if (!session) return null;
  return session.signed_in ? <Board user={session.user} /> : <Login session={session} onDone={reload} />;
}

function Board({ user }) {
  const { page, id, query } = useRoute();
  const [label, Content] = PAGES[page] ?? PAGES.overview;
  useEffect(() => {
    document.title = `${label} · graphpg worker`;
  }, [label]);
  return (
    <>
      <Sidebar current={PAGES[page] ? page : "overview"} user={user} />
      {page === "jobs" && id ? <JobDetail key={id} id={id} /> : <Content query={query} />}
    </>
  );
}

createRoot(document.getElementById("app")).render(<App />);
