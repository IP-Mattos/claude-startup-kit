import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";

// @ts-expect-error process is a nodejs global
const host = process.env.TAURI_DEV_HOST;

// Every webview Tauri runs on reads woff2, so the woff fallback that @fontsource
// lists next to each woff2 would only make the bundle bigger.
const dropWoffFallback = (): Plugin => ({
  name: "drop-woff-fallback",
  enforce: "pre",
  transform(code, id) {
    if (!/[/\\]@fontsource[/\\].+\.css$/.test(id)) return;
    return code.replace(/,\s*url\([^)]+\.woff\)\s*format\('woff'\)/g, "");
  },
});

// https://vite.dev/config/
export default defineConfig(async () => ({
  plugins: [dropWoffFallback(), react()],

  // Vite options tailored for Tauri development and only applied in `tauri dev` or `tauri build`
  //
  // 1. prevent Vite from obscuring rust errors
  clearScreen: false,
  // 2. tauri expects a fixed port, fail if that port is not available
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    watch: {
      // 3. tell Vite to ignore watching `src-tauri`
      ignored: ["**/src-tauri/**"],
    },
  },

  // Build optimizations for Tauri (Edge WebView2 / Chromium on Windows,
  // WKWebView on macOS, WebKitGTK on Linux — all support modern ES).
  build: {
    target: "es2022",
    minify: "esbuild",
    cssCodeSplit: true,
    sourcemap: false,
    assetsInlineLimit: 4096,
    rollupOptions: {
      output: {
        manualChunks(id) {
          // V3 theme CSS — split each theme into its own chunk so dynamic
          // imports from lib/themes load only what's needed.
          const themeMatch = id.match(/[/\\]src[/\\]v3[/\\]themes[/\\]([^/\\]+)\.css$/);
          if (themeMatch) return `theme-${themeMatch[1]}`;

          if (!id.includes("node_modules")) return undefined;
          if (id.includes("/react/") || id.includes("/react-dom/") || id.includes("/scheduler/")) {
            return "vendor-react";
          }
          if (id.includes("/@tauri-apps/")) {
            return "vendor-tauri";
          }
          if (id.includes("/lucide-react/")) {
            return "vendor-icons";
          }
          if (id.includes("/@fontsource/")) {
            return "vendor-fonts";
          }
          return undefined;
        },
      },
    },
  },
}));
