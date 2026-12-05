// The private TCP service's origin. Do not accept a URL or socket path.
export function connectorOrigin(port) {
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
        throw new Error("a loopback TCP port is required");
    }
    return `http://127.0.0.1:${port}`;
}
