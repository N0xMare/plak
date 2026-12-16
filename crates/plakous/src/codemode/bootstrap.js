// The Code Mode API of a djs cell. The script's value is `install`, which the
// host calls once with its host functions, the cell's tool definitions and
// its retained `store` values; `install` defines the API as globals and
// returns `runCell`, which runs the compiled cell body.
(function install(
  nativeTool,
  nativeContent,
  nativeNotify,
  nativeYield,
  nativeTimer,
  nativeStored,
  definitionsJson,
  initialStoredJson,
) {
  const imageDetails = new Set(["auto", "low", "high", "original"]);
  const imageHelperExpects =
    "image expects a non-empty image URL string, an object with image_url and optional detail, or a raw MCP image block";
  const audioHelperExpects =
    "audio expects a non-empty audio URL string, an object with audio_url, or a raw MCP audio block";
  const invalidImageOutput =
    "Tool call failed: invalid image output. Pass a base64 data URI instead";
  const remoteImageOutput =
    "Tool call failed: remote image URLs are not supported in tool outputs. Pass a base64 data URI instead";
  const invalidAudioOutput =
    "Tool call failed: invalid audio output. Pass a base64 data URI instead";
  const jsonParse = JSON.parse;
  const jsonStringify = JSON.stringify;
  const objectKeys = Object.keys;
  const cloneValue = (value) =>
    value === undefined ? undefined : jsonParse(jsonStringify(value));

  function stringify(value) {
    if (
      value === undefined ||
      value === null ||
      typeof value === "boolean" ||
      typeof value === "number" ||
      typeof value === "bigint" ||
      typeof value === "string"
    ) {
      return String(value);
    }
    const encoded = jsonStringify(value);
    return encoded === undefined ? String(value) : encoded;
  }

  function errorText(error) {
    if (!error) return String(error);
    const message = error.message;
    const label = message && error.name ? `${error.name}: ${message}` : message;
    if (error.stack && label && !error.stack.startsWith(label)) {
      return `${label}\n${error.stack}`;
    }
    return error.stack || label || String(error);
  }

  function storageKey(value, helper) {
    try {
      return `${value}`;
    } catch {
      throw `${helper} key must be a string`;
    }
  }

  function checkStoredDepth(value, depth) {
    if (value === null || typeof value !== "object") return;
    if (depth >= 40) throw new RangeError("stored value nests deeper than 40 levels");
    const keys = objectKeys(value);
    for (let index = 0; index < keys.length; index++) {
      checkStoredDepth(value[keys[index]], depth + 1);
    }
  }

  function storedValue(key, value) {
    let encoded;
    try {
      encoded = jsonStringify(value);
    } catch (error) {
      throw errorText(error);
    }
    if (encoded === undefined) {
      throw `Unable to store ${jsonStringify(key)}. Only plain serializable objects can be stored.`;
    }
    const normalized = jsonParse(encoded);
    checkStoredDepth(normalized, 0);
    return normalized;
  }

  const definitions = jsonParse(definitionsJson);
  const stored = new Map(Object.entries(jsonParse(initialStoredJson)));
  const storedWrites = new Map();
  const declaredTools = Object.create(null);
  const invokeTool = (name, input) => {
    const encodedInput = input === undefined ? "null" : jsonStringify(input);
    return nativeTool(name, encodedInput)
      .then(jsonParse, (payload) => Promise.reject(jsonParse(payload)));
  };
  // The deferred catalog's `tools.search(query)` and `tools.call(name, args)`.
  const shaped = {
    search: (query) =>
      query !== null && typeof query === "object" ? query : { query: query === undefined ? "" : query },
    call: (name, args) => ({ name, arguments: jsonStringify(args === undefined || args === null ? {} : args) }),
  };
  for (const definition of definitions) {
    const shape = shaped[definition.kind];
    declaredTools[definition.name] = shape
      ? (...args) => invokeTool(definition.tool_name, shape(...args))
      : (input) => invokeTool(
        definition.tool_name,
        input === undefined && definition.kind === "function" ? {} : input,
      );
  }
  const tools = new Proxy(declaredTools, {
    get(target, property) {
      if (typeof property !== "string") return Reflect.get(target, property);
      return target[property] || ((input) => invokeTool(property, input));
    },
  });
  Object.freeze(tools);

  function text(value) {
    nativeContent(jsonStringify({ type: "text", text: stringify(value) }));
  }

  function notify(value) {
    const notification = stringify(value);
    if (!notification.trim()) throw "notify expects non-empty text";
    nativeNotify(notification);
  }

  function image(value, detail) {
    let imageUrl;
    let embeddedDetail;
    if (typeof value === "string") {
      imageUrl = value;
    } else if (
      value &&
      typeof value === "object" &&
      !Array.isArray(value) &&
      Object.hasOwn(value, "image_url")
    ) {
      if (typeof value.image_url !== "string") throw imageHelperExpects;
      imageUrl = value.image_url;
      embeddedDetail = value.detail;
    } else if (value && typeof value === "object" && !Array.isArray(value)) {
      if (typeof value.type !== "string") throw imageHelperExpects;
      if (value.type !== "image") {
        throw `image only accepts MCP image blocks, got ${jsonStringify(value.type)}`;
      }
      if (typeof value.data !== "string" || !value.data) {
        throw "image expected MCP image data";
      }
      const mimeType =
        typeof value.mimeType === "string" && value.mimeType
          ? value.mimeType
          : typeof value.mime_type === "string" && value.mime_type
            ? value.mime_type
            : "application/octet-stream";
      imageUrl = value.data.toLowerCase().startsWith("data:")
        ? value.data
        : `data:${mimeType};base64,${value.data}`;
      const metadataDetail = value._meta?.["codex/imageDetail"];
      if (imageDetails.has(metadataDetail)) embeddedDetail = metadataDetail;
    } else {
      throw imageHelperExpects;
    }

    if (!imageUrl) throw imageHelperExpects;
    const separator = imageUrl.indexOf(":");
    if (separator < 0) throw invalidImageOutput;
    const scheme = imageUrl.slice(0, separator).toLowerCase();
    if (scheme === "http" || scheme === "https") throw remoteImageOutput;
    if (scheme !== "data") throw invalidImageOutput;

    if (detail !== undefined && detail !== null && typeof detail !== "string") {
      throw "image detail must be a string when provided";
    }
    if (
      embeddedDetail !== undefined &&
      embeddedDetail !== null &&
      typeof embeddedDetail !== "string"
    ) {
      throw "image detail must be a string when provided";
    }
    const selectedDetail = detail ?? embeddedDetail ?? "high";
    if (typeof selectedDetail !== "string") {
      throw "image detail must be one of: auto, low, high, original";
    }
    const normalizedDetail = selectedDetail.toLowerCase();
    if (!imageDetails.has(normalizedDetail)) {
      throw "image detail must be one of: auto, low, high, original";
    }
    nativeContent(jsonStringify({
      type: "image",
      url: imageUrl,
      detail: normalizedDetail,
    }));
  }

  function audio(value) {
    let audioUrl;
    if (typeof value === "string") {
      audioUrl = value;
    } else if (
      value &&
      typeof value === "object" &&
      !Array.isArray(value) &&
      Object.hasOwn(value, "audio_url")
    ) {
      if (typeof value.audio_url !== "string") throw audioHelperExpects;
      audioUrl = value.audio_url;
    } else if (value && typeof value === "object" && !Array.isArray(value)) {
      if (typeof value.type !== "string") throw audioHelperExpects;
      if (value.type !== "audio") {
        throw `audio only accepts MCP audio blocks, got ${jsonStringify(value.type)}`;
      }
      if (typeof value.data !== "string" || !value.data) {
        throw "audio expected MCP audio data";
      }
      const mimeType =
        typeof value.mimeType === "string" && value.mimeType
          ? value.mimeType
          : typeof value.mime_type === "string" && value.mime_type
            ? value.mime_type
            : "application/octet-stream";
      audioUrl = value.data.toLowerCase().startsWith("data:")
        ? value.data
        : `data:${mimeType};base64,${value.data}`;
    } else {
      throw audioHelperExpects;
    }
    if (!audioUrl) throw audioHelperExpects;
    const separator = audioUrl.indexOf(":");
    if (separator < 0 || audioUrl.slice(0, separator).toLowerCase() !== "data") {
      throw invalidAudioOutput;
    }
    nativeContent(jsonStringify({ type: "audio", url: audioUrl }));
  }

  function generatedImage(value) {
    if (!value || typeof value !== "object" || Array.isArray(value)) {
      throw "generatedImage expects an image generation result object";
    }
    const outputHint = value.output_hint;
    if (outputHint !== undefined && typeof outputHint !== "string") {
      throw "generatedImage output_hint must be a string when provided";
    }
    image(value);
    if (outputHint !== undefined) {
      text(outputHint);
    }
  }

  function store(key, value) {
    const normalizedKey = storageKey(key, "store");
    const normalizedValue = storedValue(normalizedKey, value);
    stored.set(normalizedKey, normalizedValue);
    storedWrites.set(normalizedKey, normalizedValue);
  }

  function load(key) {
    const normalizedKey = storageKey(key, "load");
    return stored.has(normalizedKey) ? cloneValue(stored.get(normalizedKey)) : undefined;
  }

  function yield_control() {
    try {
      nativeYield();
    } catch (error) {
      return Promise.reject(error);
    }
    return Promise.resolve();
  }

  const timers = new Map();
  let nextTimer = 1;
  function setTimeout(callback, delayMs) {
    if (typeof callback !== "function") throw new TypeError("setTimeout expects a function");
    const id = nextTimer++;
    timers.set(id, callback);
    const delay = Math.max(0, Math.trunc(Number(delayMs) || 0));
    nativeTimer(delay).then(() => {
      const due = timers.get(id);
      if (due) {
        timers.delete(id);
        due();
      }
    });
    return id;
  }

  function clearTimeout(id) {
    timers.delete(id);
  }

  const EXIT = Symbol("exit");
  function exit() { throw EXIT; }

  const allTools = Object.freeze(definitions.map((tool) => Object.freeze({
    name: tool.name,
    description: tool.description,
  })));
  function toolSchema(name) {
    if (typeof name !== "string" || !name) {
      throw "toolSchema expects a non-empty tool name";
    }
    const definition = definitions.find((tool) =>
      tool.name === name || tool.tool_name === name
    );
    if (!definition) return undefined;
    return cloneValue({
      inputSchema: definition.input_schema ?? null,
      outputSchema: definition.output_schema ?? null,
    });
  }

  const api = {
    tools,
    call_tool: (name, input) => invokeTool(`${name}`, input),
    ALL_TOOLS: allTools,
    toolSchema,
    text,
    image,
    audio,
    generatedImage,
    notify,
    store,
    load,
    yield_control,
    exit,
    setTimeout,
    clearTimeout,
  };
  for (const name of objectKeys(api)) {
    Object.defineProperty(globalThis, name, {
      value: api[name],
      writable: false,
      enumerable: false,
      configurable: false,
    });
  }

  // A failure is rethrown for the host to report, after the cell's stored
  // writes, which survive it.
  return async function runCell(body, inputJson) {
    try {
      await body(jsonParse(inputJson));
    } catch (error) {
      if (error !== EXIT) {
        nativeStored(jsonStringify(Object.fromEntries(storedWrites)));
        throw error;
      }
    }
    return jsonStringify(Object.fromEntries(storedWrites));
  };
})
