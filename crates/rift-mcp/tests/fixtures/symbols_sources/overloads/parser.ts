export function helper(value: number): number {
  return value + 1;
}

export function parse(text: string): number;
export function parse(value: number): number;
export function parse(input: string | number): number {
  return helper(Number(input));
}

export function run(): number {
  return parse("12") + parse(3);
}
