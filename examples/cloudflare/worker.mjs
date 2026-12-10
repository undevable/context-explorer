// Minimal /v1/systemone gateway for `cx`: forwards decision-model scoring
// requests to Workers AI (@cf/cloudflare/clef-flash). Auth: Bearer $API_KEY.
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (request.method === "GET" && url.pathname === "/health") {
      return Response.json({ ok: true });
    }
    if (request.method !== "POST" || url.pathname !== "/v1/systemone") {
      return Response.json({ error: "not found" }, { status: 404 });
    }
    const auth = request.headers.get("Authorization") || "";
    if (!env.API_KEY || auth !== `Bearer ${env.API_KEY}`) {
      return Response.json({ error: "unauthorized" }, { status: 401 });
    }
    try {
      const body = await request.json();
      const response = await env.AI.run("@cf/cloudflare/clef-flash", {
        model: "clef-flash",
        state: body.state,
        questions: body.questions,
      });
      return Response.json(response);
    } catch (err) {
      return Response.json({ error: String(err) }, { status: 500 });
    }
  },
};
