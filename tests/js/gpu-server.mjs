// armless-gpu.js on a TCP port, on Dawn (the `webgpu` npm package): what armless-gpu-server is for
// wgpu. A program outside a guest then uses the GPU as it would from a page, such as the Vulkan
// driver's tests:
//
//   npm install --prefix /tmp/webgpu webgpu
//   WEBGPU_MODULE=/tmp/webgpu/node_modules/webgpu/index.js node tests/js/gpu-server.mjs 7071 &
//   ARMLESS_GPU=127.0.0.1:7071 cargo test --release -p armless-vulkan
import net from "node:net";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const ArmlessGPU = createRequire(import.meta.url)(path.join(root, "js/armless-gpu.js"));
const { Session } = ArmlessGPU._internal;
const where = process.env.WEBGPU_MODULE;
const webgpu = await import(where ? pathToFileURL(where).href : "webgpu");
Object.assign(globalThis, webgpu.globals);
const gpu = webgpu.create([]);
const adapter = await gpu.requestAdapter();
if (!adapter) throw new Error("Dawn found no adapter");

const server = net.createServer({ noDelay: true, allowHalfOpen: true }, (socket) => {
  const conn = { write: (b) => socket.write(b), close: () => socket.end(), abort: () => socket.destroy() };
  const consume = () => socket.resume();
  const s = new Session(conn, gpu.requestAdapter(), { log: console.warn, wgsl_features: gpu.wgslLanguageFeatures, consume });
  // Taken again once the session says it can take more
  socket.on("data", (b) => { socket.pause(); s.data(b); });
  socket.on("end", () => s.idle.then(() => s.close(null, true)));
  socket.on("error", () => {});
  socket.on("close", () => s.close());
});
server.listen(Number(process.argv[2] ?? 7070), "127.0.0.1", () => {
  console.error(`armless-gpu.js: ${adapter.info.description || adapter.info.vendor} (Dawn) on 127.0.0.1:${server.address().port}`);
});
