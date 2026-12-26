import { defineConfig } from "vitest/config";
import vue from "@vitejs/plugin-vue";
import cssInjectedByJsPlugin from "vite-plugin-css-injected-by-js";
import tsconfigPaths from "vite-tsconfig-paths";
import { stringify } from "yaml";
import pluginConfig from "./src/plugin.config";

export default defineConfig({
  plugins: [
    tsconfigPaths(),
    cssInjectedByJsPlugin(),
    vue({
      template: {
        compilerOptions: {
          isCustomElement: (tag) => tag.startsWith("cider-") || tag.startsWith("clossless-"),
        },
      },
    }),
    {
      name: "emit-plugin-yml",
      apply: "build",
      buildStart() {
        this.emitFile({
          fileName: "plugin.yml",
          type: "asset",
          source: stringify(pluginConfig),
        });
      },
    },
  ],
  build: {
    outDir: "dist",
    minify: "esbuild",
    lib: {
      entry: "src/main.ts",
      fileName: "plugin",
      formats: ["es"],
    },
    target: ["es2020", "chrome108"],
  },
  test: {
    environment: "happy-dom",
  },
  server: {
    port: 3059,
    host: "127.0.0.1",
    cors: true,
  },
  define: {
    "process.env": JSON.stringify({
      cider: "2",
    }),
    cplugin: JSON.stringify({
      ce_prefix: pluginConfig.ce_prefix,
      identifier: pluginConfig.identifier,
    }),
  },
});
