import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { defineConfig } from "vitepress";
import release from "./release.json" with { type: "json" };
import { author, ecosystem } from "./theme/site.ts";

// GitHub's heading slugs: lower case, punctuation dropped (dots included), each space a hyphen
function githubSlug(heading: string): string {
  return heading
    .trim()
    .toLowerCase()
    .replace(/<[^>]*>/g, "")
    .replace(/[^\p{L}\p{N}\p{M}\- _]/gu, "")
    .replace(/ /g, "-");
}

// Custom domain (graphpg.com) is served at the root; SITE_BASE overrides it if needed
const base = process.env.SITE_BASE ?? "/";
// the public address of the site, for canonical links, the sitemap and social cards (absolute URLs)
const siteUrl = (process.env.SITE_URL || "https://graphpg.com/").replace(/\/?$/, "/");

// Optional Search Console HTML meta tag verification token (DNS verification is preferred for graphpg.com)
const googleVerification = process.env.GOOGLE_SITE_VERIFICATION;

const description =
  "graphpg turns a PostgreSQL schema into type-safe GraphQL and REST APIs, with the GraphQL SDL and OpenAPI 3.1 files your TypeScript types are generated from.";

const siteOrigin = siteUrl.replace(/\/$/, "");

// structured data: unified @graph connecting graphpg.com with mihai.ltd, innovi.pro, innovi.care and retroagile.com
const structuredData = {
  "@context": "https://schema.org",
  "@graph": [
    {
      "@type": "Person",
      "@id": "https://mihai.ltd/#person",
      name: author.name,
      alternateName: author.alternateName,
      url: author.site,
      jobTitle: "Software Architect",
      worksFor: { "@id": "https://innovi.pro/#organization" },
      sameAs: [
        author.site,
        author.company.url,
        siteOrigin,
        ...ecosystem.map((p) => p.url),
        author.github,
        author.linkedin,
        author.youtube,
        author.devto,
      ],
      creatorOf: [{ "@id": `${siteOrigin}/#software` }, ...ecosystem.map((p) => ({ "@id": p.id }))],
    },
    {
      "@type": "Organization",
      "@id": "https://innovi.pro/#organization",
      name: author.company.displayName,
      url: author.company.url,
      email: author.company.email,
      founder: { "@id": "https://mihai.ltd/#person" },
      sameAs: [author.company.url, author.site, siteOrigin, ...ecosystem.map((p) => p.url), author.linkedin],
    },
    {
      "@type": "WebSite",
      "@id": `${siteOrigin}/#website`,
      name: "graphpg",
      url: siteOrigin,
      description,
      author: { "@id": "https://mihai.ltd/#person" },
      publisher: { "@id": "https://innovi.pro/#organization" },
    },
    {
      "@type": ["SoftwareSourceCode", "SoftwareApplication"],
      "@id": `${siteOrigin}/#software`,
      name: "graphpg",
      description,
      url: siteOrigin,
      applicationCategory: "DeveloperApplication",
      operatingSystem: "Linux, macOS, Docker",
      codeRepository: release.repo,
      programmingLanguage: ["Rust", "SQL"],
      runtimePlatform: "PostgreSQL",
      license: ["https://opensource.org/licenses/MIT", "https://www.apache.org/licenses/LICENSE-2.0"],
      version: release.version,
      author: { "@id": "https://mihai.ltd/#person" },
      publisher: { "@id": "https://innovi.pro/#organization" },
      isPartOf: { "@id": `${siteOrigin}/#website` },
    },
  ],
};

export default defineConfig({
  title: "graphpg",
  // page titles (seo.mjs) already say what the page is about; a short suffix keeps them whole in
  // search results, which cut titles at about 60 characters
  titleTemplate: ":title | graphpg",
  description,
  base,
  cleanUrls: true,
  lastUpdated: true,
  appearance: true,
  // the docs link to a local server (localhost:4000/graphiql) as a place to go once it runs
  ignoreDeadLinks: "localhostLinks",
  head: [
    ["link", { rel: "icon", type: "image/svg+xml", href: `${base}logo.svg` }],
    ["meta", { name: "theme-color", content: "#336791" }],
    ["meta", { name: "author", content: author.name }],
    ["link", { rel: "author", href: author.site }],
    ["meta", { property: "og:type", content: "website" }],
    ["meta", { property: "og:site_name", content: "graphpg" }],
    ["meta", { property: "og:image", content: `${siteUrl}og.png` }],
    ["meta", { property: "og:image:alt", content: "graphpg: GraphQL and REST, generated from PostgreSQL" }],
    ["meta", { name: "twitter:card", content: "summary_large_image" }],
    ["meta", { name: "twitter:image", content: `${siteUrl}og.png` }],
    ["script", { type: "application/ld+json" }, JSON.stringify(structuredData)],
    ...(googleVerification
      ? [
          ["meta", { name: "google-site-verification", content: googleVerification }] as [
            string,
            Record<string, string>,
          ],
        ]
      : []),
  ],
  sitemap: { hostname: siteUrl },
  // crawlers read robots.txt at the root of graphpg.com and discover sitemap.xml from it
  buildEnd({ outDir }) {
    writeFileSync(join(outDir, "robots.txt"), `User-agent: *\nAllow: /\n\nSitemap: ${siteUrl}sitemap.xml\n`);
  },
  // per page: the canonical address, and a social card titled and described like the page
  transformHead({ pageData, title, description: pageDescription }) {
    const path = pageData.relativePath.replace(/(^|\/)index\.md$/, "$1").replace(/\.md$/, "");
    const url = `${siteUrl}${path}`;
    const head: [string, Record<string, string>, string?][] = [];
    // documentation pages: a breadcrumb trail (Home › Docs › page) and the page as a TechArticle
    if (path !== "") {
      const crumbs = [{ name: "graphpg", item: siteUrl }];
      if (path.startsWith("docs/") && path !== "docs/") crumbs.push({ name: "Docs", item: `${siteUrl}docs/` });
      crumbs.push({ name: pageData.frontmatter.title ?? pageData.title, item: url });
      const modified = pageData.lastUpdated ? new Date(pageData.lastUpdated).toISOString() : undefined;
      const graphNodes: Record<string, unknown>[] = [
        {
          "@type": "BreadcrumbList",
          itemListElement: crumbs.map((crumb, i) => ({ "@type": "ListItem", position: i + 1, ...crumb })),
        },
        {
          "@type": "TechArticle",
          "@id": `${url}#article`,
          headline: pageData.frontmatter.title ?? pageData.title,
          description: pageDescription,
          url,
          ...(modified ? { dateModified: modified } : {}),
          image: `${siteUrl}og.png`,
          inLanguage: "en",
          author: { "@id": "https://mihai.ltd/#person" },
          publisher: { "@id": "https://innovi.pro/#organization" },
          isPartOf: { "@id": `${siteOrigin}/#website` },
          about: { "@id": `${siteOrigin}/#software` },
        },
      ];
      if (Array.isArray(pageData.frontmatter.faq) && pageData.frontmatter.faq.length > 0) {
        graphNodes.push({
          "@type": "FAQPage",
          "@id": `${url}#faq`,
          mainEntity: pageData.frontmatter.faq.map((item: { q: string; a: string }) => ({
            "@type": "Question",
            name: item.q,
            acceptedAnswer: {
              "@type": "Answer",
              text: item.a,
            },
          })),
        });
      }
      head.push([
        "script",
        { type: "application/ld+json" },
        JSON.stringify({
          "@context": "https://schema.org",
          "@graph": graphNodes,
        }),
      ]);
    }
    return [
      ...head,
      ["link", { rel: "canonical", href: url }],
      ["meta", { property: "og:url", content: url }],
      ["meta", { property: "og:title", content: title }],
      ["meta", { property: "og:description", content: pageDescription }],
      ["meta", { name: "twitter:title", content: title }],
      ["meta", { name: "twitter:description", content: pageDescription }],
    ];
  },
  markdown: {
    // heading ids as GitHub makes them, which is what the docs' #anchors were written against
    anchor: { slugify: githubSlug },
    theme: { light: "github-light", dark: "github-dark" },
    config(md) {
      // the drawings of diagrams/build.mjs become part of the page (see theme/components/Diagram.vue)
      const image = md.renderer.rules.image;
      md.renderer.rules.image = (tokens, idx, options, env, self) => {
        const token = tokens[idx];
        const src = token.attrGet("src") ?? "";
        if (/^\/diagrams\/[\w-]+\.svg$/.test(src)) {
          const svg = readFileSync(join(import.meta.dirname, "../public", src), "utf8").trim();
          return `<Diagram svg="${encodeURIComponent(svg)}" alt="${md.utils.escapeHtml(token.content)}" />`;
        }
        return image ? image(tokens, idx, options, env, self) : self.renderToken(tokens, idx, options);
      };
      // ```mermaid blocks render as diagrams in the browser (see theme/components/Mermaid.vue)
      const fence = md.renderer.rules.fence;
      md.renderer.rules.fence = (tokens, idx, options, env, self) => {
        const token = tokens[idx];
        if (token.info.trim() === "mermaid") {
          return `<Mermaid code="${encodeURIComponent(token.content)}" />`;
        }
        return fence ? fence(tokens, idx, options, env, self) : self.renderToken(tokens, idx, options);
      };
    },
  },
  themeConfig: {
    logo: "/logo.svg",
    nav: [
      { text: "Docs", link: "/docs/", activeMatch: "^/docs/" },
      { text: "GraphQL", link: "/docs/graphql-api" },
      { text: "REST", link: "/docs/rest-api" },
      { text: "MCP", link: "/docs/ai-agents#built-in-mcp-server-mcp" },
      { text: "Worker", link: "/docs/worker", activeMatch: "^/docs/worker" },
      { text: "PostgreSQL 19", link: "/docs/postgresql-19" },
      { text: "Changelog", link: "/changelog" },
      {
        text: `v${release.version}`,
        items: [
          { text: "Changelog", link: "/changelog" },
          { text: "Releases", link: `${release.repo}/releases` },
          { text: "Versioning", link: "/docs/versioning" },
          { text: "Container image", link: `${release.repo}/pkgs/container/graphpg` },
          { text: "Worker image", link: `${release.repo}/pkgs/container/graphpg-worker` },
        ],
      },
    ],
    sidebar: {
      "/": [
        {
          text: "Getting started",
          items: [
            { text: "Introduction", link: "/docs/" },
            { text: "PostgreSQL 19", link: "/docs/postgresql-19" },
            { text: "AI agents", link: "/docs/ai-agents" },
            { text: "End-to-end type safety", link: "/docs/type-safety" },
            { text: "Configuration", link: "/docs/configuration" },
            { text: "Schema mapping", link: "/docs/schema-mapping" },
            { text: "Views", link: "/docs/views" },
            { text: "Metrics", link: "/docs/metrics" },
            { text: "Nullability", link: "/docs/nullability" },
          ],
        },
        {
          text: "APIs",
          items: [
            { text: "GraphQL API", link: "/docs/graphql-api" },
            { text: "REST API", link: "/docs/rest-api" },
            { text: "MCP server", link: "/docs/ai-agents#built-in-mcp-server-mcp" },
            { text: "GraphQL and OpenAPI parity", link: "/docs/graphql-openapi-parity" },
            { text: "Subscriptions", link: "/docs/subscriptions" },
          ],
        },
        {
          text: "Security",
          items: [
            { text: "Authentication and RLS", link: "/docs/authentication" },
            { text: "Federation and RBAC", link: "/docs/federation-and-rbac" },
          ],
        },
        {
          text: "Beyond the schema",
          items: [
            { text: "Event triggers", link: "/docs/events" },
            { text: "PostgreSQL extensions", link: "/docs/extensions" },
            { text: "Other databases and files", link: "/docs/foreign-data" },
            { text: "Extending graphpg", link: "/docs/extending" },
          ],
        },
        {
          text: "Background worker",
          items: [
            { text: "Overview", link: "/docs/worker" },
            { text: "Jobs and schedules", link: "/docs/worker-jobs" },
            { text: "Workflows", link: "/docs/worker-workflows" },
            { text: "Files with user rights", link: "/docs/worker-user-storage" },
            { text: "Audit", link: "/docs/audit" },
            { text: "Worker UI", link: "/docs/worker-ui" },
            { text: "Running in production", link: "/docs/worker-deployment" },
            { text: "Configuration", link: "/docs/worker-configuration" },
          ],
        },
        {
          text: "Operations",
          items: [
            { text: "Performance", link: "/docs/performance" },
            { text: "Observability", link: "/docs/observability" },
          ],
        },
        {
          text: "Project",
          items: [
            { text: "Comparison", link: "/docs/comparison" },
            { text: "Versioning", link: "/docs/versioning" },
            { text: "Pipelines", link: "/docs/pipelines" },
            { text: "Changelog", link: "/changelog" },
          ],
        },
      ],
    },
    outline: { level: [2, 3] },
    search: { provider: "local" },
    socialLinks: [{ icon: "github", link: release.repo }],
    editLink: {
      // Pages are copies (sync.mjs): edit the source each one names. The function is sent to the
      // browser as source text, so it cannot use anything from this module.
      pattern: ({ frontmatter, filePath }) =>
        `https://github.com/mihailtd/graphpg/edit/main/${frontmatter.source ?? `packages/website/src/${filePath}`}`,
      text: "Edit this page on GitHub",
    },
  },
});
