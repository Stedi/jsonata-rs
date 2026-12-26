import { readFileSync } from "node:fs";
import jsonata from "jsonata";

const minimum = BigInt(process.argv[2]);
for (const { id, expr, input } of JSON.parse(readFileSync(0, "utf8"))) {
  const compiled = jsonata(expr);
  let iterations = 1;
  let calibrated = minimum === 0n;
  while (true) {
    let output;
    const start = process.hrtime.bigint();
    for (let i = 0; i < iterations; i++) {
      const value = await compiled.evaluate(JSON.parse(input));
      output = JSON.stringify(value) ?? "null";
    }
    const elapsed = process.hrtime.bigint() - start;
    if (calibrated) {
      console.log(JSON.stringify({ id, iterations, elapsed: Number(elapsed), output }));
      break;
    }
    calibrated = elapsed >= minimum;
    if (!calibrated) iterations *= 2;
  }
}
