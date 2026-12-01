import { defineConfig } from "vite";

// Pin the dev-server port so `tauri dev`'s devUrl always matches (design P-D3).
export default defineConfig({
  server: { port: 5179, strictPort: true },
});
