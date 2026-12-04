// porfc: Porffor's compiler as a WASI command, with no Node runtime.
// stdin: {"entry": path, "modules": {path: source}}, as JSON escaped to
// ASCII, since it's read as a byte string; stdout: C.
import './porfc_shim.js';
import compile from './compiler/index.js';

const readStdin = () => {
  let src;
  Porffor.c`{
  size_t cap = 1 << 16, n = 0, got;
  u8 *buf = malloc(cap);
  while ((got = fread(buf + n, 1, cap - n, stdin)) > 0) { n += got; if (n == cap) buf = realloc(buf, cap *= 2); }
  src = porf_bstr_of((const char*)buf, (u32)n);
  free(buf);
}`;
  return src;
};

// writes msg to stderr and exits; console.error would need dup(), which WASI lacks
const fail = msg => {
  const m = 'porfc: ' + msg + '\n';
  Porffor.c`{
  const u32 p = porf_jv_ptr(m), n = *(u32*)(MEM + p);
  fflush(stdout);
  if (porf_jv_type(m) == 195) fwrite(MEM + p + 4, 1, n, stderr);
  else for (u32 i = 0; i < n; i++) fputc((int)((u16*)(MEM + p + 4))[i] & 0x7f, stderr);
  exit(1);
}`;
};

const main = () => {
  const { entry, modules } = JSON.parse(readStdin());
  globalThis.file = entry;
  try {
    compile(modules[entry], true, { runtimeImports: modules });
  } catch (e) {
    fail(e?.message ?? String(e));
  }
};
main();
