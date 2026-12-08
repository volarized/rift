import { Fragment } from "react";
import type { CliArgument, CliCommand, CliReference } from "@/components/cli-reference.generated";
import reference from "../../public/cli.json";

const document = reference as CliReference;

/** One command of the reference, by its path below `rift`: `server start`. */
export function CliCommandReference({ path }: { path: string }) {
  const command = document.commands.find((candidate) => candidate.path.join(" ") === path);
  if (!command) throw new Error(`CLI reference has no command named ${path}`);
  return <CliCommandView command={command} />;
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
              <td>
                <InlineCode text={variable.effect} />
              </td>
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

/**
 * A description from the command tree, with each backtick span drawn as `<code>`. An
 * unclosed backtick stays as text.
 */
function InlineCode({ text }: { text: string }) {
  const parts = text.split("`");
  const closed = parts.length % 2 === 1;
  return parts.map((part, index) => {
    const key = `${index}:${part}`;
    if (index % 2 === 0) return <Fragment key={key}>{part}</Fragment>;
    if (!closed && index === parts.length - 1) return <Fragment key={key}>{`\`${part}`}</Fragment>;
    return <code key={key}>{part}</code>;
  });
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
            <td>
              <InlineCode text={argument.help} />
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

/** The about line, usage, and arguments of one command. */
export function CliCommandView({ command }: { command: CliCommand }) {
  return (
    <div>
      <p>
        <InlineCode text={command.about} />
      </p>
      {command.long_about ? (
        <p>
          <InlineCode text={command.long_about} />
        </p>
      ) : null}
      <pre>
        <code>{command.usage}</code>
      </pre>
      <CliArguments arguments={command.arguments} />
    </div>
  );
}
