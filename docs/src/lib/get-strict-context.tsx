import * as React from "react";

function useStrictContext<T>(context: React.Context<T | undefined>, name?: string): T {
  const value = React.useContext(context);
  if (value === undefined) {
    throw new Error(`useContext must be used within ${name ?? "a Provider"}`);
  }
  return value;
}

export { useStrictContext };
