import { execFileSync, spawnSync } from 'node:child_process';
import {
  appendFileSync,
  existsSync,
  globSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { parseArgs } from 'node:util';

type TestCase = Record<string, unknown>;

type PendingCase = {
  group: string;
  destination: string;
  dataset: string | undefined;
  expressionFile: string | undefined;
  index: number;
  fixture: TestCase;
};

type BuiltIns = { reference: Set<string>; rust: Set<string> };

type Runner = { name: string; command: string; args: string[] };

const suite = 'tests/testsuite';
const categories = ['groups', 'skip'];
const metadata = ['category', 'comment', 'description', 'function', 'strictExpectedError'];
const outcomes = ['code', 'error', 'result', 'result_re', 'undefinedResult'];
const testFields = ['expr', 'expr-file', 'data', 'dataset', 'bindings', 'depth', 'timelimit', 'unordered'];
const knownFields = new Set([...metadata, ...outcomes, ...testFields]);
const nonInputFields = [...metadata, ...outcomes, 'token', 'unordered'];
const leadingFunctionCall = /^(?:\s|\/\*.*?\*\/|\()*\$(\w+)\s*\(/s;

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function readCases(path: string): TestCase[] {
  const document: unknown = JSON.parse(readFileSync(path, 'utf8'), (_key, value: unknown) => {
    if (typeof value === 'number' && !Number.isFinite(value)) {
      throw new Error(`Number out of range in ${path}`);
    }
    return value;
  });
  const cases: unknown[] = Array.isArray(document) ? document : [document];
  return cases.map((fixture) => {
    if (!isObject(fixture) || outcomes.filter((key) => Object.hasOwn(fixture, key)).length !== 1) {
      throw new Error(`Expected one outcome per test case in ${path}`);
    }
    return fixture;
  });
}

function writeCases(path: string, cases: TestCase[]): void {
  mkdirSync(dirname(path), { recursive: true });
  const document = cases.length === 1 ? cases[0] : cases;
  writeFileSync(path, `${JSON.stringify(document, null, 4)}\n`);
}

function caseKey(fixture: TestCase, exclude: string[]): string {
  const keys = Object.keys(fixture).sort().filter((key) => !exclude.includes(key));
  return JSON.stringify(Object.fromEntries(keys.map((key) => [key, fixture[key]])));
}

function checkUpstreamPath(path: string): void {
  if (realpathSync(path) !== path) {
    throw new Error(`Unexpected symbolic link in upstream path ${path}`);
  }
}

function checkAsset(source: string, destination: string): void {
  checkUpstreamPath(source);
  if (existsSync(destination) && !readFileSync(destination).equals(readFileSync(source))) {
    throw new Error(`Upstream changed ${destination}. Resolve the difference before importing dependent cases.`);
  }
}

function copyAsset(source: string, destination: string): void {
  if (existsSync(destination)) return;
  mkdirSync(dirname(destination), { recursive: true });
  writeFileSync(destination, readFileSync(source), { flag: 'wx' });
}

function assetName(name: unknown): string {
  if (typeof name === 'string' && /^[\w-]+(?:\.[\w-]+)*$/.test(name)) return name;
  throw new Error(`Unsupported fixture asset name ${JSON.stringify(name)}`);
}

function newCases(upstreamSuite: string) {
  const pending: PendingCase[] = [];
  const conflicts = new Set<string>();
  const upstreamGroups = join(upstreamSuite, 'groups');
  checkUpstreamPath(upstreamGroups);
  const paths = globSync('**/*.json', { cwd: upstreamGroups }).sort();
  if (!paths.length) throw new Error(`No fixtures found in ${upstreamGroups}`);
  for (const upstreamPath of paths) {
    // build.rs embeds these paths in generated Rust and infers ignored tests from them.
    if (!/^[\w-]+\/[\w-]+(?:\.[\w-]+)*\.json$/.test(upstreamPath) ||
        upstreamPath.startsWith('skip/') || upstreamPath.includes('datasets') ||
        upstreamPath.includes('customsuite') || upstreamPath.endsWith('.upstream.json')) {
      throw new Error(`Unsupported upstream fixture path ${upstreamPath}`);
    }
    const source = join(upstreamGroups, upstreamPath);
    checkUpstreamPath(source);
    const path = upstreamPath.replace(/^boolean-expresssions\//, 'boolean-expressions/');
    const additions = path.replace(/\.json$/, '.upstream.json');
    const originals = categories.map((category) => join(suite, category, path));
    const companions = categories.map((category) => join(suite, category, additions));
    const localCases = [...originals, ...companions].filter(existsSync).flatMap(readCases);
    const existing = new Set(localCases.map((fixture) => caseKey(fixture, metadata)));
    const inputs = new Set(localCases.map((fixture) => caseKey(fixture, nonInputFields)));
    const destination = originals.some(existsSync) ? additions : path;

    for (const [index, fixture] of readCases(source).entries()) {
      // Assets can change without a corresponding change to the case JSON.
      let dataset: string | undefined;
      if (typeof fixture.dataset === 'string') {
        dataset = `${assetName(fixture.dataset)}.json`;
        checkAsset(join(upstreamSuite, 'datasets', dataset), join(suite, 'datasets', dataset));
      }
      let expressionFile: string | undefined;
      if (Object.hasOwn(fixture, 'expr-file')) {
        const name = assetName(fixture['expr-file']);
        if (!name.endsWith('.jsonata')) throw new Error(`Expected a .jsonata expression file in ${source}`);
        expressionFile = join(dirname(source), name);
        for (const category of categories) {
          checkAsset(expressionFile, join(suite, category, dirname(path), name));
        }
      } else if (typeof fixture.expr !== 'string') {
        throw new Error(`Missing expression in ${source} case ${index + 1}`);
      }
      const key = caseKey(fixture, metadata);
      if (existing.has(key)) continue;
      if (inputs.has(caseKey(fixture, nonInputFields))) {
        conflicts.add(path);
        continue;
      }
      existing.add(key);
      pending.push({ group: dirname(path), destination, dataset, expressionFile, index: index + 1, fixture });
    }
  }
  return { pending, conflicts };
}

function testBinary(args: string[]): string {
  const output = execFileSync('cargo', [
    'test', '--locked', '--test', 'testsuite', '--no-run', '--message-format=json-render-diagnostics', ...args,
  ], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] });
  for (const line of output.trimEnd().split('\n')) {
    const message: unknown = JSON.parse(line);
    if (
      isObject(message) && message.reason === 'compiler-artifact' && typeof message.executable === 'string' &&
      isObject(message.target) && message.target.name === 'testsuite' &&
      Array.isArray(message.target.kind) && message.target.kind.includes('test')
    ) {
      return message.executable;
    }
  }
  throw new Error('Cargo did not produce the testsuite executable');
}

function testFixture(runners: Runner[], testName: string): string | undefined {
  for (const { name, command, args } of runners) {
    const result = spawnSync(command, [...args, '--exact', testName], {
      encoding: 'utf8', timeout: 10_000, killSignal: 'SIGKILL', maxBuffer: 64 * 1024 * 1024,
    });
    if (result.error) {
      if ('code' in result.error && result.error.code === 'ETIMEDOUT') return `${name} timed out`;
      throw result.error;
    }
    if (!/^running 1 test$/m.test(result.stdout)) {
      throw new Error(`Fixture runner did not start the test:\n${result.stdout}${result.stderr}`);
    }
    if (result.status !== 0) return `failed on ${name}`;
    if (!result.stdout.includes('1 passed')) {
      throw new Error(`Expected one passing test:\n${result.stdout}${result.stderr}`);
    }
  }
}

function unsupportedAssertion(fixture: TestCase): string | undefined {
  const unsupported = Object.keys(fixture).filter((key) => !knownFields.has(key)).sort();
  if (unsupported.length) return `the Rust harness does not check ${unsupported.join(', ')}`;
  if (Object.hasOwn(fixture, 'error')) {
    const error = fixture.error;
    if (!isObject(error) || Object.keys(error).length !== 1 || !Object.hasOwn(error, 'code')) {
      return 'the Rust harness only checks error codes';
    }
  }
}

function testsImplementedFunction({ fixture, group, expressionFile }: PendingCase, builtIns: BuiltIns): boolean {
  const { reference, rust } = builtIns;
  const declared = typeof fixture.function === 'string' ? fixture.function.replace(/^[#$]+/, '') : '';
  if (reference.has(declared)) return rust.has(declared);

  const functionGroup = /^(?:function|hof)-(.+)$/.exec(group);
  if (functionGroup) {
    const name = [...reference].find((name) => name.toLowerCase() === functionGroup[1].toLowerCase());
    if (name) return rust.has(name);
  }

  const expression = expressionFile ? readFileSync(expressionFile, 'utf8') : fixture.expr;
  const call = typeof expression === 'string' && leadingFunctionCall.exec(expression);
  return Boolean(call && reference.has(call[1]) && rust.has(call[1]));
}

function classify(upstreamSuite: string, pending: PendingCase[], builtIns: BuiltIns) {
  const classified = new Map<string, TestCase[]>();
  const activeFailures: string[] = [];
  let skipped = 0;
  if (!pending.length) return { activeFailures, skipped };

  const scratch = mkdtempSync(join(suite, 'groups', 'upstream-sync-'));
  const expressionAssets = new Map<string, string>();
  try {
    const probe = join(scratch, 'case.json');
    writeCases(probe, [{ expr: '1', result: 1 }]);
    const testName = `test_${probe.toLowerCase().replace(/[^a-z0-9]+/g, '_')}`;
    const native = testBinary(['--all-features']);
    const wasm = testBinary(['--target', 'wasm32-wasip1']);
    const compiled = join(scratch, 'testsuite.cwasm');
    execFileSync('wasmtime', ['compile', '-C', 'cache=n', wasm, '-o', compiled], { stdio: 'inherit' });
    const runners = [
      { name: 'native Rust', command: native, args: [] },
      { name: 'WASI', command: 'wasmtime', args: ['run', '-C', 'cache=n', '--allow-precompiled', '--dir=.', compiled] },
    ];
    const smokeFailure = testFixture(runners, testName);
    if (smokeFailure) throw new Error(`The fixture runner failed its smoke test: ${smokeFailure}`);

    for (const entry of pending) {
      let { fixture } = entry;
      const { dataset, expressionFile } = entry;
      if (dataset) {
        copyAsset(join(upstreamSuite, 'datasets', dataset), join(suite, 'datasets', dataset));
      }

      if (expressionFile) {
        writeFileSync(join(scratch, basename(expressionFile)), readFileSync(expressionFile));
      }

      let category = 'skip';
      let failure = unsupportedAssertion(fixture);
      if (!failure) {
        if (Object.hasOwn(fixture, 'code') || Object.hasOwn(fixture, 'error')) {
          fixture = { ...fixture, strictExpectedError: true };
        }
        writeCases(probe, [fixture]);
        failure = testFixture(runners, testName);
        if (!failure || testsImplementedFunction(entry, builtIns)) category = 'groups';
      }

      const destination = join(suite, category, entry.destination);
      if (category === 'skip') skipped++;
      if (failure) {
        process.stdout.write(`${destination} (upstream case ${entry.index}): ${failure}\n`);
        if (category === 'groups') activeFailures.push(`- \`${destination}\` (upstream case ${entry.index}) ${failure}`);
      }
      const cases = classified.get(destination) ?? [];
      cases.push(fixture);
      classified.set(destination, cases);

      if (expressionFile) {
        const asset = join(dirname(destination), basename(expressionFile));
        const existingSource = expressionAssets.get(asset);
        if (existingSource && existingSource !== expressionFile) {
          throw new Error(`Multiple upstream expressions map to ${asset}`);
        }
        expressionAssets.set(asset, expressionFile);
      }
    }
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }

  for (const [destination, source] of expressionAssets) copyAsset(source, destination);
  for (const [destination, cases] of classified) {
    const existing = existsSync(destination) ? readCases(destination) : [];
    writeCases(destination, [...existing, ...cases]);
  }
  return { activeFailures, skipped };
}

function registeredFunctions(source: string, pattern: RegExp): Set<string> {
  const matches = readFileSync(source, 'utf8').matchAll(pattern);
  const names = new Set(Array.from(matches, (match) => match[1]));
  if (!['sum', 'now', 'millis'].every((name) => names.has(name))) {
    throw new Error(`Could not read built-in registrations in ${source}`);
  }
  return names;
}

function sync(checkout: string, tag: string): void {
  const upstreamSuite = join(checkout, 'test/test-suite');
  if (!existsSync(join(upstreamSuite, 'groups'))) throw new Error(`No upstream test suite found at ${upstreamSuite}`);
  const revision = execFileSync('git', ['-C', checkout, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
  const registered = execFileSync('git', ['-C', checkout, 'rev-parse', '--verify', `refs/tags/${tag}^{commit}`], {
    encoding: 'utf8',
  }).trim();
  if (revision !== registered) throw new Error(`The upstream checkout is not at ${tag}`);

  checkUpstreamPath(join(checkout, 'src/jsonata.js'));
  const builtIns = {
    reference: registeredFunctions(join(checkout, 'src/jsonata.js'), /(?:staticFrame|environment)\.bind\(\s*['"](\w+)['"]\s*,\s*defineFunction\(/g),
    rust: registeredFunctions('src/lib.rs', /bind_native!\(\s*"(\w+)"/g),
  };
  const { pending, conflicts } = newCases(upstreamSuite);
  const { activeFailures, skipped } = classify(upstreamSuite, pending, builtIns);
  const functions = [...builtIns.reference].sort().map((name) =>
    `- \`$${name}\` (${builtIns.rust.has(name) ? 'registered in Rust' : 'missing in Rust'})`,
  );
  const release = `[${tag}](https://github.com/jsonata-js/jsonata/releases/tag/${tag}) (\`${revision}\`)`;
  const report = [`# Upstream JSONata\n\nRelease ${release}.\n\n## Built-in functions\n`, ...functions];
  if (conflicts.size) {
    report.push('\n## Changed expectations for existing cases\n', ...[...conflicts].sort().map((path) => `- \`${path}\``));
  }
  const reportText = `${report.join('\n')}\n`;
  writeFileSync(join(suite, 'UPSTREAM.md'), reportText);

  const passing = pending.length - skipped - activeFailures.length;
  const summary = `Imported ${passing} passing, ${activeFailures.length} failing, and ${skipped} skipped cases.`;
  process.stdout.write(`${summary}\n`);
  const summaryPath = process.env.GITHUB_STEP_SUMMARY;
  if (summaryPath) {
    appendFileSync(summaryPath, `${summary}\n\n${reportText}`);
    if (activeFailures.length) {
      appendFileSync(summaryPath, `\n## Failing cases added to the active suite\n\n${activeFailures.join('\n')}\n`);
    }
  }
}

const { values, positionals } = parseArgs({
  options: { help: { type: 'boolean', short: 'h' } },
  allowPositionals: true,
});
if (values.help || positionals.length !== 2) {
  process.stdout.write('Usage: node scripts/sync-jsonata.mts <upstream-checkout> <release-tag>\n');
  process.exitCode = values.help ? 0 : 1;
} else {
  const [checkout, tag] = positionals;
  sync(realpathSync(checkout), tag);
}
