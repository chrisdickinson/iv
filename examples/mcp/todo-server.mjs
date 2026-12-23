// A to-do list as an MCP server over stdio, with no dependencies: one JSON-RPC
// message per line. The list lives in memory, until the server exits.
import { createInterface } from "node:readline";

const items = [];

const item = {
  type: "object",
  properties: { id: { type: "integer" }, text: { type: "string" }, done: { type: "boolean" } },
  required: ["id", "text", "done"],
  additionalProperties: false,
};

const tools = {
  add: {
    description: "Adds an item to the list.",
    inputSchema: {
      type: "object",
      properties: { text: { type: "string", description: "What to do." } },
      required: ["text"],
      additionalProperties: false,
    },
    outputSchema: item,
    run({ text }) {
      const added = { id: items.length + 1, text, done: false };
      items.push(added);
      return added;
    },
  },
  list: {
    description: "Returns every item, done or not.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    outputSchema: {
      type: "object",
      properties: { items: { type: "array", items: item } },
      required: ["items"],
      additionalProperties: false,
    },
    run: () => ({ items }),
  },
  finish: {
    description: "Marks an item done.",
    inputSchema: {
      type: "object",
      properties: { id: { type: "integer", description: "The item's id." } },
      required: ["id"],
      additionalProperties: false,
    },
    outputSchema: item,
    run({ id }) {
      const found = items.find((item) => item.id === id);
      if (!found) throw new Error(`no item ${id}`);
      found.done = true;
      return found;
    },
  },
};

const methods = {
  initialize: ({ protocolVersion }) => ({
    protocolVersion,
    capabilities: { tools: {} },
    serverInfo: { name: "todo", version: "1.0.0" },
  }),
  ping: () => ({}),
  "tools/list": () => ({
    tools: Object.entries(tools).map(([name, { run, ...tool }]) => ({ name, ...tool })),
  }),
  "tools/call": ({ name, arguments: args = {} }) => {
    try {
      const result = tools[name].run(args);
      return {
        content: [{ type: "text", text: JSON.stringify(result) }],
        structuredContent: result,
      };
    } catch (error) {
      return { content: [{ type: "text", text: error.message }], isError: true };
    }
  },
};

for await (const line of createInterface({ input: process.stdin })) {
  if (!line.trim()) continue;
  const { id, method, params = {} } = JSON.parse(line);
  if (id === undefined) continue; // A notification; nothing to answer.
  const reply = methods[method]
    ? { result: methods[method](params) }
    : { error: { code: -32601, message: `unknown method ${method}` } };
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id, ...reply }) + "\n");
}
