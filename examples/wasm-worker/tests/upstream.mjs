const encoder = new TextEncoder();
let requests = 0;
let cancelled = 0;
let rejected = 0;
let firstDispatchAt, retryDispatchAt;

export function events(model, text, index) {
    const id = "resp_fixture_" + index;
    const item = "msg_fixture_" + index;
    const part = { type: "output_text", text };
    const message = { type: "message", id: item, role: "assistant", status: "completed", content: [part] };
    return [
        { type: "response.created", response: { id, object: "response", status: "in_progress", model } },
        { type: "response.output_item.added", output_index: 0, item: { ...message, status: "in_progress", content: [] } },
        { type: "response.content_part.added", output_index: 0, content_index: 0, part: { ...part, text: "" } },
        { type: "response.output_text.delta", output_index: 0, content_index: 0, delta: text },
        { type: "response.output_text.done", output_index: 0, content_index: 0, text },
        { type: "response.content_part.done", output_index: 0, content_index: 0, part },
        { type: "response.output_item.done", output_index: 0, item: message },
        { type: "response.completed", response: { id, object: "response", status: "completed", model,
            output: [message], usage: { input_tokens: 8, output_tokens: 4, total_tokens: 12 } } },
    ].map((event, sequence_number) => encoder.encode("data: " + JSON.stringify({ ...event, sequence_number }) + "\n\n"));
}

const pause = (ms) => new Promise(resolve => setTimeout(resolve, ms));

export default {
    async fetch(request, env) {
        const url = new URL(request.url);
        if (url.pathname === "/counts" && request.method === "GET") {
            return Response.json({requests, cancelled, rejected,
                retryDelayMs: retryDispatchAt - firstDispatchAt});
        }
        const physical = ++requests;
        if (env.CASE === "retry") {
            if (physical === 1) firstDispatchAt = Date.now();
            if (physical === 2) retryDispatchAt = Date.now();
        }
        const index = env.CASE === "retry" ? Math.max(1, physical - 1) :
            env.CASE === "durable-reopen" ? physical + 1 :
            env.CASE === "durable-line" ? 2 :
            env.CASE === "durable-settle" ? 1 : physical;
        const refuse = () => {
            rejected++;
            return new Response("offline fixture refused request shape", {status: 422});
        };
        if (url.href !== "https://api.openai.com/v1/responses" ||
            request.method !== "POST" || request.headers.get("authorization") !== "Bearer offline-fixture-only") {
            return refuse();
        }
        const body = await request.json();
        if (body.model !== "gpt-5.6-luna" || body.stream !== true || body.store !== false ||
            body.previous_response_id || body.tools?.length || body.max_output_tokens !== 128) {
            return refuse();
        }
        let messages = body.input.filter(item => item.role === "user" || item.role === "assistant")
            .map(item => [item.role, item.content.map(part => part.text).join("")]);
        if (env.CASE === "durable-line") {
            const namedState = messages.filter(([role, text]) =>
                role === "user" && text.includes("<session_state>") && text.includes("imported: 12"));
            if (namedState.length !== 1) return refuse();
            messages = messages.filter(message => message !== namedState[0]);
        }
        const first = [["user", "first question"]];
        const second = [...first, ["assistant", "first café"], ["user", "follow-up question"]];
        const third = [...second, ["assistant", "second answer"], ["user", "cancel this stream"]];
        const expected = [first, second, third][index - 1];
        if (JSON.stringify(messages) !== JSON.stringify(expected)) return refuse();
        if (env.CASE === "retry" && physical === 1) {
            return new Response('{"error":{"type":"rate_limit_error"}}', { status: 429, headers: {
                "content-type": "application/json",
                "retry-after": new Date(Math.ceil((firstDispatchAt + 3000) / 1000) * 1000).toUTCString(),
            }});
        }
        if (env.CASE === "redirect") {
            return new Response(null, { status: 307, headers: {
                location: "https://invalid.example/foreign",
            }});
        }
        if (env.CASE === "malformed") {
            return new Response('data: {"type":\n\n', { headers: {
                "content-type": "text/event-stream", "x-should-retry": "false",
            }});
        }
        const interrupted = index === 3 || env.CASE === "durable-reset";
        const frames = events(body.model, interrupted ? "waiting" : ["first café", "second answer"][index - 1], index);
        if (env.CASE === "truncated") frames.length = 1;
        if (interrupted) frames.length = 4;
        let pending;
        const bodyStream = new ReadableStream({
            async pull(controller) {
                if (frames.length === 0) {
                    if (interrupted) {
                        await new Promise(resolve => { pending = resolve; });
                    } else {
                        controller.close();
                    }
                    return;
                }
                const frame = frames.shift();
                // Make UTF-8 cross a real streaming read boundary.
                const split = frame.indexOf(0xc3) + 1;
                if (split > 0) {
                    frames.unshift(frame.slice(split));
                    controller.enqueue(frame.slice(0, split));
                } else {
                    controller.enqueue(frame);
                }
                await pause(4);
            },
            cancel() {
                if (interrupted) cancelled++;
                pending?.();
            },
        });
        return new Response(bodyStream, { headers: {
            "content-type": "text/event-stream",
            "x-request-id": "req_fixture_" + index,
            ...(env.CASE === "truncated" ? { "x-should-retry": "false" } : {}),
        }});
    },
};
