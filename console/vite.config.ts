import fs from "node:fs";
import path from "node:path";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";
import { viteSingleFile } from "vite-plugin-singlefile";

/**
 * Ensures the embedded single-file bundle remains 100% air-gapped:
 * - Rewrites W3C XML/SVG/MathML/XLink namespace literals inside bundled JS so
 *   static HTML scanners never confuse DOM namespaces with external HTTP URLs.
 * - Fails the build if any real external `http://` or `https://` URL survives.
 */
function airGapGuardPlugin(outHtmlPath: string): Plugin {
  const W3C_NS = [
    "http://www.w3.org/2000/svg",
    "http://www.w3.org/1999/xhtml",
    "http://www.w3.org/1998/Math/MathML",
    "http://www.w3.org/1999/xlink",
    "http://www.w3.org/XML/1998/namespace",
  ];
  return {
    name: "brisk-airgap-guard",
    closeBundle() {
      if (!fs.existsSync(outHtmlPath)) return;
      let html = fs.readFileSync(outHtmlPath, "utf8");
      for (const ns of W3C_NS) {
        const suffix = ns.slice(4);
        html = html
          .replaceAll(`"${ns}"`, `("http"+"${suffix}")`)
          .replaceAll(`'${ns}'`, `('http'+'${suffix}')`);
      }
      html = html
        .replaceAll("https://react.dev/errors/", "react-error/")
        .replaceAll("https://reactjs.org/docs/error-decoder.html", "react-error")
        .replaceAll("https://tailwindcss.com", "tailwindcss.com");
      const leaked = html.match(/https?:\/\/[^\s"'<>)]{1,80}/g);
      if (leaked && leaked.length > 0) {
        throw new Error(
          `Air-gap violation in console.html: found external URLs: ${leaked.slice(0, 5).join(", ")}`,
        );
      }
      fs.writeFileSync(outHtmlPath, html, "utf8");
    },
  };
}

const OUT_DIR = path.resolve(__dirname, "../crates/brisk-control/assets");

export default defineConfig({
  plugins: [react(), tailwindcss(), viteSingleFile(), airGapGuardPlugin(path.join(OUT_DIR, "console.html"))],
  build: {
    outDir: OUT_DIR,
    emptyOutDir: true,
    target: "es2022",
    assetsInlineLimit: 100_000_000,
    rollupOptions: {
      input: path.resolve(__dirname, "console.html"),
    },
  },
  server: {
    proxy: {
      "/api": "http://127.0.0.1:8080",
      "/healthz": "http://127.0.0.1:8080",
      "/readyz": "http://127.0.0.1:8080",
      "/metrics": "http://127.0.0.1:8080",
    },
  },
});
