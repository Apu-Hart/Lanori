const versionedFile = /^\/releases\/(\d+\.\d+\.\d+)\/(?:(?:Lanori|TerraLink)-\1-(?:win-x64\.exe|source\.zip|licenses\.zip|SHA256SUMS\.txt)|update\.(?:json|sig))$/;
const legacyInstaller = "/releases/0.4.8/TerraLink-0.4.8-win-x64.exe";

function notFound() {
  return new Response("Not found", { status: 404, headers: { "Cache-Control": "no-store" } });
}

export default {
  async fetch(request, env) {
    if (request.method !== "GET" && request.method !== "HEAD") {
      return new Response(null, { status: 405, headers: { Allow: "GET, HEAD" } });
    }

    const path = new URL(request.url).pathname;
    const versioned = versionedFile.exec(path);
    if (path !== "/announcements.json" && path !== "/update/update.json") {
      if (!versioned) return notFound();
      if (path !== legacyInstaller && !(await env.RELEASES.head(`release-ready/${versioned[1]}`))) {
        return notFound();
      }
    }

    const key = path.slice(1);
    const head = request.method === "HEAD";
    const object = head ? await env.RELEASES.head(key) : await env.RELEASES.get(key);
    if (object === null) return notFound();

    const headers = new Headers();
    object.writeHttpMetadata(headers);
    headers.set("X-TerraLink-Distribution", "2");
    headers.set("X-Lanori-Distribution", "3");
    headers.set("Cache-Control", versioned ? "public, max-age=31536000, immutable" : "no-store");
    headers.set("ETag", object.httpEtag);
    headers.set("Content-Length", String(object.size));
    return new Response(head ? null : object.body, { headers });
  },
};
