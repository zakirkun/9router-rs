// Writes the seed golden cases (tests/golden/cases). Agents add more cases as
// plain JSON files; this script only (re)creates the seeds.
import { writeFileSync, mkdirSync } from "node:fs";
import { resolve, join } from "node:path";

const dir = resolve(process.cwd(), "tests/golden/cases");
mkdirSync(dir, { recursive: true });

const tools = [{ type: "function", function: { name: "get_weather", description: "Weather", parameters: { type: "object", properties: { city: { type: "string" } }, required: ["city"] } } }];

const cases = {
  req_openai_to_claude_basic: {
    kind: "request", source: "openai", target: "claude", model: "claude-sonnet-4-20250514", provider: "anthropic", stream: true,
    credentials: { apiKey: "sk-ant-api-test" },
    body: { model: "x", max_tokens: 512, temperature: 0.2, messages: [{ role: "system", content: "Be brief." }, { role: "user", content: "Hello" }] },
  },
  req_openai_to_claude_tools: {
    kind: "request", source: "openai", target: "claude", model: "claude-sonnet-4-20250514", provider: "anthropic", stream: true,
    credentials: { apiKey: "sk-ant-api-test" },
    body: {
      model: "x", tools, tool_choice: "auto",
      messages: [
        { role: "user", content: "Weather in Paris?" },
        { role: "assistant", content: null, tool_calls: [{ id: "call_1", type: "function", function: { name: "get_weather", arguments: "{\"city\":\"Paris\"}" } }] },
        { role: "tool", tool_call_id: "call_1", content: "Sunny" },
      ],
    },
  },
  req_claude_to_openai_basic: {
    kind: "request", source: "claude", target: "openai", model: "gpt-4o", provider: "openai", stream: true,
    body: { model: "x", max_tokens: 256, system: "Be brief.", messages: [{ role: "user", content: [{ type: "text", text: "Hello" }] }] },
  },
  req_claude_to_openai_tools: {
    kind: "request", source: "claude", target: "openai", model: "gpt-4o", provider: "openai", stream: false,
    body: {
      model: "x", max_tokens: 1024,
      tools: [{ name: "get_weather", description: "Weather", input_schema: { type: "object", properties: { city: { type: "string" } } } }],
      messages: [
        { role: "user", content: "Weather in Paris?" },
        { role: "assistant", content: [{ type: "text", text: "Checking." }, { type: "tool_use", id: "toolu_1", name: "get_weather", input: { city: "Paris" } }] },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "toolu_1", content: "Sunny" }] },
      ],
    },
  },
  req_openai_to_gemini_basic: {
    kind: "request", source: "openai", target: "gemini", model: "gemini-2.5-flash", provider: "gemini", stream: true,
    body: { model: "x", max_tokens: 300, temperature: 0.5, messages: [{ role: "system", content: "Be brief." }, { role: "user", content: "Hello" }] },
  },
  req_gemini_to_openai_basic: {
    kind: "request", source: "gemini", target: "openai", model: "gpt-4o", provider: "openai", stream: true,
    body: { systemInstruction: { parts: [{ text: "Be brief." }] }, contents: [{ role: "user", parts: [{ text: "Hello" }] }], generationConfig: { maxOutputTokens: 100 } },
  },
  req_responses_to_openai_basic: {
    kind: "request", source: "openai-responses", target: "openai", model: "gpt-4o", provider: "openai", stream: true,
    body: { model: "x", instructions: "Be brief.", input: [{ role: "user", content: [{ type: "input_text", text: "Hello" }] }] },
  },
  req_openai_to_responses_basic: {
    kind: "request", source: "openai", target: "openai-responses", model: "gpt-5", provider: "codex", stream: true,
    body: { model: "x", messages: [{ role: "system", content: "Be brief." }, { role: "user", content: "Hello" }] },
  },
  resp_claude_to_openai_text: {
    kind: "response", source: "openai", target: "claude", model: "claude-sonnet-4", provider: "anthropic",
    chunks: [
      { type: "message_start", message: { id: "msg_1", type: "message", role: "assistant", model: "claude-sonnet-4", content: [], usage: { input_tokens: 10, output_tokens: 1 } } },
      { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
      { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hi" } },
      { type: "content_block_stop", index: 0 },
      { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 5 } },
      { type: "message_stop" },
    ],
  },
  resp_openai_to_claude_text: {
    kind: "response", source: "claude", target: "openai", model: "gpt-4o", provider: "openai",
    chunks: [
      { id: "chatcmpl-1", object: "chat.completion.chunk", created: 1, model: "gpt-4o", choices: [{ index: 0, delta: { role: "assistant", content: "" }, finish_reason: null }] },
      { id: "chatcmpl-1", object: "chat.completion.chunk", created: 1, model: "gpt-4o", choices: [{ index: 0, delta: { content: "Hi" }, finish_reason: null }] },
      { id: "chatcmpl-1", object: "chat.completion.chunk", created: 1, model: "gpt-4o", choices: [{ index: 0, delta: {}, finish_reason: "stop" }], usage: { prompt_tokens: 5, completion_tokens: 2, total_tokens: 7 } },
    ],
  },
  resp_gemini_to_openai_text: {
    kind: "response", source: "openai", target: "gemini", model: "gemini-2.5-flash", provider: "gemini",
    chunks: [
      { candidates: [{ content: { role: "model", parts: [{ text: "Hi" }] } }], modelVersion: "gemini-2.5-flash", responseId: "r1" },
      { candidates: [{ content: { role: "model", parts: [{ text: " there" }] }, finishReason: "STOP" }], usageMetadata: { promptTokenCount: 4, candidatesTokenCount: 2, totalTokenCount: 6 }, modelVersion: "gemini-2.5-flash", responseId: "r1" },
    ],
  },
  resp_openai_to_responses_text: {
    kind: "response", source: "openai-responses", target: "openai", model: "gpt-4o", provider: "openai",
    chunks: [
      { id: "chatcmpl-1", object: "chat.completion.chunk", created: 1, model: "gpt-4o", choices: [{ index: 0, delta: { role: "assistant", content: "Hi" }, finish_reason: null }] },
      { id: "chatcmpl-1", object: "chat.completion.chunk", created: 1, model: "gpt-4o", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] },
      { id: "chatcmpl-1", object: "chat.completion.chunk", created: 1, model: "gpt-4o", choices: [], usage: { prompt_tokens: 5, completion_tokens: 2, total_tokens: 7 } },
    ],
  },
  nonstream_claude_body_to_openai: {
    kind: "nonstream", source: "openai", target: "claude",
    body: { id: "msg_1", type: "message", role: "assistant", model: "claude-sonnet-4", content: [{ type: "text", text: "Hi" }], stop_reason: "end_turn", usage: { input_tokens: 3, output_tokens: 1 } },
  },
  nonstream_openai_body_to_claude: {
    kind: "nonstream", source: "claude", target: "openai",
    body: { id: "chatcmpl-1", object: "chat.completion", created: 1, model: "gpt-4o", choices: [{ index: 0, message: { role: "assistant", content: "Hi" }, finish_reason: "stop" }], usage: { prompt_tokens: 3, completion_tokens: 1, total_tokens: 4 } },
  },
};

for (const [name, c] of Object.entries(cases)) {
  writeFileSync(join(dir, `${name}.json`), JSON.stringify(c, null, 2) + "\n");
}
console.log(`seeded ${Object.keys(cases).length} golden cases -> ${dir}`);
