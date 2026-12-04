// iv:host: a script's side of its ABI with the harness, as Wasm imports from
// module `iv`. Values cross as JSON escaped to ASCII, so both sides copy
// bytes as they are.
//
// This module is linked from Porffor's runtime root, whose property names the
// compiler may prune when only its own modules use them, so it builds and
// reads no objects of its own: results are tagged strings instead.
Porffor.c`
__attribute__((import_module("iv"), import_name("input_len"))) extern u32 iv_input_len(void);
__attribute__((import_module("iv"), import_name("input"))) extern void iv_input(u8 *out);
__attribute__((import_module("iv"), import_name("call"))) extern u32 iv_call(const u8 *request, u32 len);
__attribute__((import_module("iv"), import_name("result"))) extern void iv_result(u8 *out);
__attribute__((import_module("iv"), import_name("finish"))) extern void iv_finish(u32 ok, const u8 *json, u32 len);

// An ASCII string's bytes, whether Porffor stored it as bytes or as UTF-16.
static u8 *iv_bytes(jsval s, u32 *len) {
  const u32 p = porf_jv_ptr(s), n = *(u32*)(MEM + p);
  u8 *out = malloc(n ? n : 1);
  if (porf_jv_type(s) == 195) memcpy(out, MEM + p + 4, n);
  else for (u32 i = 0; i < n; i++) out[i] = (u8)((u16*)(MEM + p + 4))[i];
  *len = n;
  return out;
}
`;

// Escapes every character past ASCII; JSON only has them in strings.
const ascii = s => {
  let out = '';
  let start = 0;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c > 126) {
      out += s.slice(start, i) + '\\u' + c.toString(16).padStart(4, '0');
      start = i + 1;
    }
  }
  return start === 0 ? s : out + s.slice(start);
};

const input = () => {
  let json;
  Porffor.c`{
  const u32 n = iv_input_len();
  u8 *b = malloc(n ? n : 1);
  iv_input(b);
  json = porf_bstr_of((const char*)b, n);
  free(b);
}`;
  return JSON.parse(json);
};

// Calls a tool of the script's profile: the harness answers `1` and the
// result, or `0` and the error's message.
export const call = (tool, args) => {
  const request = ascii('{"tool":' + JSON.stringify(tool) + ',"args":' + JSON.stringify(args === undefined ? {} : args) + '}');
  let answer;
  Porffor.c`{
  u32 n;
  u8 *b = iv_bytes(request, &n);
  const u32 m = iv_call(b, n);
  free(b);
  u8 *out = malloc(m ? m : 1);
  iv_result(out);
  answer = porf_bstr_of((const char*)out, m);
  free(out);
}`;
  const value = JSON.parse(answer.slice(1));
  if (answer.charCodeAt(0) !== 49) throw new Error(value);
  return value;
};

const finish = (ok, value) => {
  const json = ascii(JSON.stringify(value === undefined ? null : value));
  const flag = ok ? 1 : 0;
  Porffor.c`{
  u32 n;
  u8 *b = iv_bytes(json, &n);
  iv_finish((u32)flag.val, b, n);
  free(b);
}`;
};

// Runs a script's default export on its input, reporting what it returns
// or resolves to, or the message of what it throws.
export const run = main => {
  const fail = e => finish(false, String(e instanceof Error ? e.message : e));
  try {
    const out = main(input());
    if (out instanceof Promise) out.then(value => finish(true, value), fail);
    else finish(true, out);
  } catch (e) {
    fail(e);
  }
};
