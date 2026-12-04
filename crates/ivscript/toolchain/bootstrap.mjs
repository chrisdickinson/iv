// Compiles porfc.js, Porffor's compiler as a WASI command, to C, by running
// Porffor's compiler from source under Node in its worker mode: without its
// Node runtime, so porfc has none either.
//
// node --experimental-import-text bootstrap.mjs <porffor checkout> <out.c>
import fs from 'node:fs';
import path from 'node:path';

const [porffor, out] = process.argv.slice(2).map(p => path.resolve(p));
process.argv = ['node', 'bootstrap', '--quiet', '--no-gc'];
const { default: compile } = await import(path.join(porffor, 'compiler/index.js'));
const entry = path.join(porffor, 'porfc.js');
globalThis.file = entry;

// The compiler prints C with console.log when given no output file.
const log = console.log;
let c = '';
console.log = text => { c += text; };
try {
  compile(fs.readFileSync(entry, 'utf8'), true, {});
} finally {
  console.log = log;
}
fs.writeFileSync(out, c);
