import { fileURLToPath, URL } from "node:url";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";

const coreUrl = process.env.VERRE_CORE_URL ?? "http://127.0.0.1:47600";

/** Strips legacy .woff and .ttf fallbacks from KaTeX CSS so only .woff2 is embedded into verre-core. */
function katexWoff2Only(): Plugin {
  return {
    name: "verre:katex-woff2-only",
    enforce: "pre",
    transform(code, id) {
      const cleanId = id.split("?", 1)[0]?.replace(/\\/g, "/") ?? "";
      if (!cleanId.endsWith("/katex.min.css") && !cleanId.endsWith("/katex.css")) return null;
      return {
        code: code.replace(/,\s*url\([^)]*\.(?:woff|ttf)\)\s*format\(["'](?:woff|truetype)["']\)/g, ""),
        map: null,
      };
    },
  };
}

export default defineConfig({
  plugins: [katexWoff2Only(), react(), tailwindcss()],
  resolve: {
    alias: { "~": fileURLToPath(new URL("./src", import.meta.url)) },
  },
  server: {
    host: "127.0.0.1",
    port: 5733,
    strictPort: false,
    proxy: {
      "/api": { target: coreUrl, changeOrigin: false, ws: true },
    },
  },
  preview: { host: "127.0.0.1" },
  build: {
    target: "es2022",
    chunkSizeWarningLimit: 900,
    rolldownOptions: {
      output: {
        codeSplitting: {
          groups: [{ name: "ui", test: /[\\/]node_modules[\\/](?:react|react-dom|scheduler|@base-ui|@floating-ui)[\\/]/ }],
        },
      },
    },
  },
});
