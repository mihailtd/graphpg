import { lazy, Suspense, useEffect } from "react";
import { createRoot } from "react-dom/client";
import { useApi } from "./api.js";
import { Login, signOut, useSession } from "./login.jsx";
import { JobDetail, Jobs, Logs, Overview, Queues, Schedules, Targets, Workers } from "./pages.jsx";
import { useRoute } from "./router.js";
import { WorkflowDetail, Workflows } from "./workflows.jsx";
import "@xyflow/react/dist/base.css";
import "./style.css";

// With its libraries, only for those who edit
const WorkflowEditor = lazy(() => import("./editor.jsx"));

const PAGES = {
  overview: ["Overview", Overview],
  workflows: ["Workflows", Workflows],
  queues: ["Queues", Queues],
  jobs: ["Jobs", Jobs],
  schedules: ["Schedules", Schedules],
  targets: ["Targets", Targets],
  workers: ["Workers", Workers],
  logs: ["Logs", Logs],
  edit: ["Edit workflow", WorkflowEditor],
};

const DETAILS = { jobs: JobDetail, workflows: WorkflowDetail, edit: WorkflowEditor };

const PageLink = ({ page, current }) => (
  <a href={`#/${page}`} aria-current={page === current ? "page" : undefined}>
    {PAGES[page][0]}
  </a>
);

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
        {Object.keys(PAGES)
          .filter((page) => page !== "edit")
          .map((page) => (
            <PageLink key={page} page={page} current={current === "edit" ? "workflows" : current} />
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
  const [title, Content] = PAGES[page] ?? PAGES.overview;
  const Detail = id && DETAILS[page];
  useEffect(() => {
    document.title = `${title} · graphpg worker`;
  }, [title]);
  return (
    <>
      <Sidebar current={PAGES[page] ? page : "overview"} user={user} />
      <Suspense fallback={<main />}>
        {Detail ? <Detail key={id} id={id} query={query} /> : <Content key={query.get("from")} id={id} query={query} />}
      </Suspense>
    </>
  );
}

createRoot(document.getElementById("app")).render(<App />);
