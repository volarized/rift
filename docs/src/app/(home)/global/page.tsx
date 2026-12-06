import { ArrowSquareOutIcon } from "@phosphor-icons/react/dist/ssr";
import type { Metadata } from "next";
import Link from "next/link";

import {
  GLOBAL_MCP_ENDPOINT,
  GLOBAL_REST_ENDPOINT,
  globalOpenApiUrl,
} from "@/components/global/constants";
import { GlobalConsole } from "@/components/global/global-console";
import { CODE, CopyButton, LABEL } from "@/components/global/mcp/ui";

export const metadata: Metadata = {
  title: "Global",
  description:
    "Console for the rift global index: send requests to the global API from your browser.",
};

export default function GlobalPage() {
  return (
    // The home layout width, not the prose column: the console needs the room.
    <main className="mx-auto w-full max-w-(--fd-layout-width) px-4 py-16 md:px-6">
      <GlobalConsole
        title="Global"
        info={
          <>
            <dl className="divide-y divide-border border border-border">
              {[
                { label: "REST", endpoint: GLOBAL_REST_ENDPOINT },
                { label: "MCP", endpoint: GLOBAL_MCP_ENDPOINT },
              ].map(({ label, endpoint }) => (
                <div
                  key={label}
                  className="grid grid-cols-[3rem_minmax(0,1fr)_auto] items-center gap-3 px-3 py-2"
                >
                  <dt className={LABEL}>{label}</dt>
                  <dd className={`min-w-0 overflow-x-auto ${CODE}`}>
                    <code className="whitespace-nowrap">{endpoint}</code>
                  </dd>
                  <dd>
                    <CopyButton label={`Copy the ${label} endpoint`} value={endpoint} />
                  </dd>
                </div>
              ))}
            </dl>
            <p className="text-muted-foreground">
              The API accepts anonymous requests and records daily request counts. A{" "}
              <code className="font-mono text-[13px]">DNT: 1</code> header opts out; see{" "}
              <Link
                className="underline underline-offset-2 hover:text-foreground"
                href="/docs/privacy"
              >
                Privacy
              </Link>
              .
            </p>
            <a
              href={globalOpenApiUrl()}
              target="_blank"
              rel="noreferrer noopener"
              className="inline-flex min-h-6 w-fit items-center gap-1.5 font-mono text-[0.6875rem] uppercase tracking-[0.16em] text-muted-foreground underline underline-offset-4 transition-colors hover:text-foreground focus-visible:text-foreground"
            >
              OpenAPI document
              <ArrowSquareOutIcon aria-hidden="true" size={12} />
            </a>
          </>
        }
      >
        <p className="text-muted-foreground">
          Rift provides detailed codebase intelligence about most popular OSS libraries. You can
          take a look at the collected information via API and MCP interfaces below.
        </p>
      </GlobalConsole>
    </main>
  );
}
