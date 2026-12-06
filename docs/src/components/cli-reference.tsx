import type { CliArgument, CliCommand, CliReference } from "@/components/cli-reference.generated";
import reference from "../../public/cli.json";

const document = reference as CliReference;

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

/** The about line, usage, and arguments of one command. */
export function CliCommandView({ command }: { command: CliCommand }) {
  return (
    <div>
      <p>{command.about}</p>
      {command.long_about ? <p>{command.long_about}</p> : null}
      <pre>
        <code>{command.usage}</code>
      </pre>
      <CliArguments arguments={command.arguments} />
    </div>
  );
}
