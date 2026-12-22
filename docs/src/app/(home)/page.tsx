import { ArrowUpRightIcon } from "@phosphor-icons/react/dist/ssr";
import Link from "next/link";

import { Illustration } from "@/components/landing/illustration";
import { Logo } from "@/components/logo";
import "./landing.css";

const STORIES = [
  {
    id: "context",
    statement: "Agents depend on context and tooling",
    body: "rift provides contextual, precise and well-structured codebase reading tools",
  },
  {
    id: "language-providers",
    statement: "Code facts with symbol history",
    body: "Rift combines syntax and symbol history to give agents context about the code they read",
  },
  {
    id: "dependencies",
    statement: "Source from the project and its dependencies",
    body: "Rift works in accordance with your project context and dependencies, providing details about them for your agents",
  },
  {
    id: "mcp",
    statement: "Structured code reads",
    body: "Agents find declarations, inspect syntax, and follow edges through MCP tools",
  },
] as const;

function StartLinks({ docsLabel = "Docs" }: { docsLabel?: string }) {
  return (
    <>
      <Link href="/docs/installation" className="landing-action">
        Install <ArrowUpRightIcon aria-hidden="true" weight="light" />
      </Link>
      <Link href="/docs" className="landing-action">
        {docsLabel} <ArrowUpRightIcon aria-hidden="true" weight="light" />
      </Link>
    </>
  );
}

export default function HomePage() {
  return (
    <div className="landing-page">
      <div className="landing-intro" aria-hidden="true">
        <Logo animate stitches={34} strokeWidth={0.36} />
      </div>
      <section id="overview" className="landing-cover">
        <div className="landing-masthead">
          <h1>
            <span className="landing-title">RIFT</span> <span>Codebase</span>{" "}
            <span>Intelligence</span> <span>Layer</span>
          </h1>
          <p>For agents and humans</p>
        </div>
        <div className="landing-art" aria-hidden="true">
          <Illustration name="rift" />
        </div>
        <div className="landing-actions">
          <StartLinks />
        </div>
      </section>
      {STORIES.map(({ id, statement, body }) => (
        <section key={id} id={id} className="landing-story">
          <div className="landing-copy">
            <h2>{statement}</h2>
            <p>{body}</p>
          </div>
          <div className="landing-art" aria-hidden="true">
            <Illustration name={id} />
          </div>
        </section>
      ))}
      <section id="get-started" className="landing-close">
        <h2>Bring understanding and cohesiveness to your agentic workflow</h2>
        <div className="landing-art" aria-hidden="true">
          <Illustration name="rift" />
        </div>
        <div className="landing-actions">
          <StartLinks docsLabel="Read the docs" />
        </div>
      </section>
    </div>
  );
}
