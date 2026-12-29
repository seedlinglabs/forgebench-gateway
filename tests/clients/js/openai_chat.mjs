import OpenAI from "openai";

const scenario = process.argv[2];
const client = new OpenAI({
  apiKey: process.env.FORGEBENCH_GATEWAY_TOKEN,
  baseURL: process.env.FORGEBENCH_OPENAI_BASE,
  maxRetries: 0,
});
const model = process.env.FORGEBENCH_CHAT_MODEL || "chat";
const messages = [{ role: "user", content: "Reply with exactly: hello gateway" }];

function fail(error) {
  const status = error?.status ?? error?.statusCode ?? "";
  const message = error?.message ?? String(error);
  console.error(JSON.stringify({ ok: false, status, message }));
  process.exit(2);
}

try {
  if (scenario === "chat") {
    const reply = await client.chat.completions.create({ model, messages, max_tokens: 32 });
    console.log(JSON.stringify({ ok: true, text: reply.choices[0].message.content }));
  } else if (scenario === "stream") {
    const stream = await client.chat.completions.create({
      model,
      messages,
      max_tokens: 32,
      stream: true,
    });
    let text = "";
    for await (const chunk of stream) {
      text += chunk.choices[0]?.delta?.content || "";
    }
    console.log(JSON.stringify({ ok: true, text }));
  } else if (scenario === "tools") {
    const tools = [
      {
        type: "function",
        function: {
          name: "lookup",
          parameters: { type: "object", properties: { term: { type: "string" } } },
        },
      },
    ];
    const first = await client.chat.completions.create({
      model,
      messages: [{ role: "user", content: "USE_TOOL lookup" }],
      tools,
      max_tokens: 32,
    });
    const call = first.choices[0].message.tool_calls[0];
    const second = await client.chat.completions.create({
      model,
      messages: [
        { role: "user", content: "USE_TOOL lookup" },
        first.choices[0].message,
        { role: "tool", tool_call_id: call.id, content: "lookup-ok" },
      ],
      tools,
      max_tokens: 32,
    });
    console.log(
      JSON.stringify({
        ok: true,
        name: call.function.name,
        text: second.choices[0].message.content,
      }),
    );
  } else if (scenario === "errors") {
    try {
      await client.chat.completions.create({
        model: "missing-alias",
        messages,
        max_tokens: 8,
      });
      console.log(JSON.stringify({ ok: false, message: "expected unknown alias to fail" }));
      process.exit(2);
    } catch (error) {
      console.log(JSON.stringify({ ok: true, status: error.status, message: error.message }));
    }
  } else if (scenario === "responses") {
    const reply = await client.responses.create({
      model,
      input: "Reply with exactly: hello gateway",
      store: false,
    });
    console.log(JSON.stringify({ ok: true, text: reply.output_text }));
  } else {
    fail(new Error(`unknown scenario ${scenario}`));
  }
} catch (error) {
  fail(error);
}
