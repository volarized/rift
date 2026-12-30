import type { ExampleFile } from "./example-project";

/** A repository with a frontend, a backend, and a documentation folder side by side. */
export const layoutExampleFiles: ExampleFile[] = [
  {
    path: "frontend/package.json",
    language: "json",
    code: `{
  "name": "frontend",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "vite"
  },
  "dependencies": {
    "react": "^19.2.0"
  }
}
`,
  },
  {
    path: "frontend/bun.lock",
    language: "jsonc",
    excerpt: true,
    code: `{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "name": "frontend",
      "dependencies": {
        "react": "^19.2.0",
      },
    },
  },
}
`,
  },
  {
    path: "frontend/src/App.tsx",
    language: "tsx",
    code: `export function App() {
  return <h1>Hello</h1>;
}
`,
  },
  {
    path: "backend/pyproject.toml",
    language: "toml",
    code: `[project]
name = "backend"
version = "0.1.0"
requires-python = ">=3.12"
dependencies = ["fastapi>=0.120"]
`,
  },
  {
    path: "backend/uv.lock",
    language: "toml",
    excerpt: true,
    code: `version = 1
requires-python = ">=3.12"

[[package]]
name = "backend"
version = "0.1.0"
source = { virtual = "." }
dependencies = [
    { name = "fastapi" },
]
`,
  },
  {
    path: "backend/app/main.py",
    language: "python",
    code: `from fastapi import FastAPI

app = FastAPI()


@app.get("/health")
def health() -> dict[str, str]:
    return {"status": "ok"}
`,
  },
  {
    path: "docs/package.json",
    language: "json",
    code: `{
  "name": "docs",
  "private": true,
  "type": "module",
  "dependencies": {
    "next": "^16.0.0"
  }
}
`,
  },
  {
    path: "docs/package-lock.json",
    language: "json",
    excerpt: true,
    code: `{
  "name": "docs",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "docs",
      "dependencies": {
        "next": "^16.0.0"
      }
    }
  }
}
`,
  },
  {
    path: "docs/app/layout.tsx",
    language: "tsx",
    code: `import type { ReactNode } from "react";

export default function Layout({ children }: { children: ReactNode }) {
  return <main>{children}</main>;
}
`,
  },
  {
    path: "docs/index.md",
    language: "markdown",
    code: `# Guide

Start the frontend with \`bun run dev\`.
`,
  },
  {
    path: "docs/api.mdx",
    language: "mdx",
    code: `---
title: API
---

# API

The backend answers \`GET /health\` with its status.
`,
  },
];
