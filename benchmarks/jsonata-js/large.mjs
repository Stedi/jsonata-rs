import { readFileSync } from "node:fs";
import jsonata from "jsonata";

async function run(inputPath, expression, expectedPath) {
  const compiled = jsonata(expression);
  const input = readFileSync(inputPath, "utf8");

  const before = process.cpuUsage();
  const start = process.hrtime.bigint();
  const output = JSON.stringify(await compiled.evaluate(JSON.parse(input)));
  const elapsed = process.hrtime.bigint() - start;
  const cpu = process.cpuUsage(before);
  const peak = process.resourceUsage().maxRSS;

  if (output !== readFileSync(expectedPath, "utf8")) {
    throw new Error("output differs from the generated reference");
  }
  console.log(JSON.stringify({
    seconds: Number(elapsed) / 1e9,
    cpu: (cpu.user + cpu.system) / 1e6,
    peak_bytes: peak * 1024,
  }));
}

run(...process.argv.slice(2)).catch((error) => {
  console.error(error.code ?? error.message ?? error);
  process.exitCode = 1;
});
