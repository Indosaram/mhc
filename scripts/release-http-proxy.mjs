// Minimal HTTP CONNECT proxy for scripts/release-all.sh.
//
// Usage: bun scripts/release-http-proxy.mjs <port>
// Listens on 127.0.0.1:<port> and prints "listening <port>" once ready. release-all.sh
// forwards that port to a mac builder without direct internet over the build ssh
// connection (-R), so git, cargo, curl and bun reach GitHub, npm and crates.io through
// HTTPS_PROXY. Only CONNECT is served: every fetch in the release build is HTTPS, and bun
// cannot use a SOCKS proxy at all, which is why ssh's own -R SOCKS forward is not enough.
import net from "node:net";

const port = Number(process.argv[2]);
if (!Number.isInteger(port) || port <= 0 || port > 65535) {
	console.error("usage: release-http-proxy.mjs <port>");
	process.exit(2);
}

const server = net.createServer((client) => {
	let head = Buffer.alloc(0);
	const onData = (chunk) => {
		head = Buffer.concat([head, chunk]);
		const end = head.indexOf("\r\n\r\n");
		if (end < 0) {
			if (head.length > 16 * 1024) client.destroy();
			return;
		}
		client.off("data", onData);
		const [method, target] = head.subarray(0, end).toString("latin1").split("\r\n")[0].split(" ");
		const match = method === "CONNECT" && /^([^:\s]+):(\d+)$/.exec(target ?? "");
		if (!match) {
			client.end("HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n");
			return;
		}
		const upstream = net.connect(Number(match[2]), match[1], () => {
			client.write("HTTP/1.1 200 Connection Established\r\n\r\n");
			const rest = head.subarray(end + 4);
			if (rest.length > 0) upstream.write(rest);
			client.pipe(upstream);
			upstream.pipe(client);
		});
		upstream.on("error", () => {
			if (!client.destroyed) client.end("HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
		});
		client.on("error", () => upstream.destroy());
		client.on("close", () => upstream.destroy());
		upstream.on("close", () => client.destroy());
	};
	client.on("data", onData);
	client.on("error", () => client.destroy());
});

server.on("error", (error) => {
	console.error(`release-http-proxy: ${error.message}`);
	process.exit(1);
});
server.listen(port, "127.0.0.1", () => console.log(`listening ${port}`));
