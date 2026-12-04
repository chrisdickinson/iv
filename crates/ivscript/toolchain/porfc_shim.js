// The compiler reads its preferences from process.argv and decides whether to
// load Node's fs by whether process.version is defined. Under porfc there is no
// Node runtime, so give it argv and leave version undefined.
globalThis.process = { argv: ['porf', 'porfc', '--quiet', '--no-gc'], env: {}, stdout: { isTTY: false }, platform: 'wasi' };
