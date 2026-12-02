import { Tab, Tabs } from "fumadocs-ui/components/tabs";
import type {
  CliArgument,
  CliCommand,
  CliExample,
  CliLine,
  CliReference,
} from "@/components/cli-reference.generated";
import { type JsonSchema, type JsonValue, PayloadTree } from "@/components/json-tree";
import { Badge } from "@/components/ui/badge";
import reference from "../../public/cli.json";

const document = reference as CliReference;

const ROLE_CLASSES: Record<string, string> = {
  success: "cli-success",
  failure: "cli-failure",
  warning: "cli-warning",
  value: "cli-value",
  command: "cli-command",
  muted: "cli-muted",
};

const ERRORS_PAGE = `${process.env.NEXT_PUBLIC_BASE_PATH ?? ""}/docs/developer/errors`;

/** The anchor of a command's section: `rift-server-start`. */
function anchor(command: CliCommand): string {
  return ["rift", ...command.path].join("-");
}

function title(command: CliCommand): string {
  return ["rift", ...command.path].join(" ");
}

/** One command of the reference, by its path below `rift`: `server start`. */
export function CliCommandReference({ path }: { path: string }) {
  const command = document.commands.find((candidate) => candidate.path.join(" ") === path);
  if (!command) throw new Error(`CLI reference has no command named ${path}`);
  return <CliCommandView command={command} />;
}

/** Every visible command with its one-line description. */
export function CliCommandIndex() {
  const commands = document.commands.filter(
    (command) => command.path.length > 0 && !command.hidden,
  );
  return (
    <table>
      <thead>
        <tr>
          <th>Command</th>
          <th>Description</th>
        </tr>
      </thead>
      <tbody>
        {commands.map((command) => (
          <tr key={anchor(command)}>
            <td>
              <a href={`#${anchor(command)}`}>
                <code>{title(command)}</code>
              </a>
            </td>
            <td>{command.about}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

/** The status glyphs and the color roles a line can carry. */
export function CliGlyphs() {
  return (
    <>
      <table>
        <thead>
          <tr>
            <th>Glyph</th>
            <th>Name</th>
            <th>Meaning</th>
          </tr>
        </thead>
        <tbody>
          {document.glyphs.map((glyph) => (
            <tr key={glyph.name}>
              <td>{glyph.glyph}</td>
              <td>
                <code>[{glyph.name}]</code>
              </td>
              <td>{glyph.meaning}</td>
            </tr>
          ))}
        </tbody>
      </table>
      <table>
        <thead>
          <tr>
            <th>Role</th>
            <th>Marks</th>
          </tr>
        </thead>
        <tbody>
          {document.roles.map((role) => (
            <tr key={role.name}>
              <td>
                <span className={ROLE_CLASSES[role.name]}>{role.name}</span>
              </td>
              <td>{role.meaning}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </>
  );
}

/** The process exit codes. */
export function CliExitCodes() {
  return (
    <table>
      <thead>
        <tr>
          <th>Code</th>
          <th>Meaning</th>
        </tr>
      </thead>
      <tbody>
        {document.exit_codes.map((exit) => (
          <tr key={exit.code}>
            <td>
              <code>{exit.code}</code>
            </td>
            <td>{exit.meaning}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

/** The environment variables the CLI reads, and the global arguments. */
export function CliEnvironment() {
  return (
    <>
      <table>
        <thead>
          <tr>
            <th>Variable</th>
            <th>Effect</th>
            <th>Commands</th>
          </tr>
        </thead>
        <tbody>
          {document.environment.map((variable) => (
            <tr key={variable.name}>
              <td>
                <code>{variable.name}</code>
              </td>
              <td>{variable.effect}</td>
              <td>
                {variable.commands.length === 0
                  ? "every command"
                  : variable.commands.map((path) => ["rift", ...path].join(" ")).join(", ")}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <CliArguments arguments={document.global_arguments} />
    </>
  );
}

function argumentName(argument: CliArgument): string {
  if (argument.kind === "positional") return `<${argument.value_name ?? argument.id}>`;
  const names = [
    argument.short ? `-${argument.short}` : null,
    argument.long ? `--${argument.long}` : null,
  ].filter(Boolean);
  return names.join(", ");
}

function CliArguments({ arguments: listed }: { arguments: CliArgument[] }) {
  const shown = listed.filter((argument) => !argument.hidden);
  if (shown.length === 0) return null;
  return (
    <table>
      <thead>
        <tr>
          <th>Argument</th>
          <th>Value</th>
          <th>Default</th>
          <th>Description</th>
        </tr>
      </thead>
      <tbody>
        {shown.map((argument) => (
          <tr key={argument.id}>
            <td>
              <code>{argumentName(argument)}</code>
              {argument.required ? " (required)" : null}
            </td>
            <td>
              {argument.possible_values.length > 0 ? (
                <code>{argument.possible_values.join(" | ")}</code>
              ) : argument.kind === "option" && argument.value_name ? (
                <code>{`<${argument.value_name}>`}</code>
              ) : null}
            </td>
            <td>{argument.default ? <code>{argument.default}</code> : null}</td>
            <td>{argument.help}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

/** The about line, usage, arguments, failures, and examples of one command. */
export function CliCommandView({ command }: { command: CliCommand }) {
  return (
    <div>
      <p>{command.about}</p>
      {command.long_about ? <p>{command.long_about}</p> : null}
      <pre>
        <code>{command.usage}</code>
      </pre>
      <CliArguments arguments={command.arguments} />
      {command.errors.length > 0 ? (
        <p>
          Failures:{" "}
          {command.errors.map((slug, index) => (
            <span key={slug}>
              {index > 0 ? ", " : null}
              <a href={`${ERRORS_PAGE}#${slug}`}>
                <code>{slug}</code>
              </a>
            </span>
          ))}
        </p>
      ) : null}
      {command.examples.map((example) => (
        <CliExampleView
          key={example.id}
          example={example}
          schema={command.outcome_schema as JsonSchema | null}
        />
      ))}
    </div>
  );
}

function CliExampleView({ example, schema }: { example: CliExample; schema: JsonSchema | null }) {
  return (
    <section className="not-prose my-4">
      <div className="mb-2 flex flex-wrap items-center gap-2 text-sm font-medium">
        <span>{example.title}</span>
        {example.exit_code !== 0 ? (
          <Badge variant="outline" className="font-mono">
            exit {example.exit_code}
          </Badge>
        ) : null}
        {example.source === "rendered" ? (
          <Badge
            variant="outline"
            className="font-mono"
            title="Rendered by the output layer; the command did not run."
          >
            rendered
          </Badge>
        ) : null}
      </div>
      <Tabs items={example.json ? ["Terminal", "Piped", "JSON"] : ["Terminal", "Piped"]}>
        <Tab value="Terminal">
          <CliTerminal arguments={example.arguments} lines={example.terminal} />
        </Tab>
        <Tab value="Piped">
          <pre className="overflow-x-auto p-3 font-mono text-sm">
            <code>{example.piped_stdout}</code>
          </pre>
        </Tab>
        {example.json ? (
          <Tab value="JSON">
            <PayloadTree schema={schema ?? {}} value={example.json as JsonValue} />
          </Tab>
        ) : null}
      </Tabs>
    </section>
  );
}

/** A terminal session: the prompt line, then one line per written line, one span per run. */
export function CliTerminal({
  arguments: given,
  lines,
}: {
  arguments: string[];
  lines: CliLine[];
}) {
  return (
    <pre className="overflow-x-auto p-3 font-mono text-sm">
      <code>
        <div className="cli-muted">$ rift {given.join(" ")}</div>
        {lines.map((line, index) => (
          // A line has no identity of its own; its place in the session is its key.
          // biome-ignore lint/suspicious/noArrayIndexKey: lines never reorder
          <div key={index} data-stream={line.stream}>
            {line.spans.length === 0
              ? " "
              : line.spans.map((span, spanIndex) => (
                  // biome-ignore lint/suspicious/noArrayIndexKey: spans never reorder
                  <span key={spanIndex} className={span.role ? ROLE_CLASSES[span.role] : undefined}>
                    {span.text}
                  </span>
                ))}
          </div>
        ))}
      </code>
    </pre>
  );
}
