import { HttpResponse } from "msw";
import type { AnalysisSummary, SymbolResponse } from "../../api/generated/types";
import { seedNow } from "../fixtures";
import { forAnalysis, route } from "./common";

/** Source positions in the fixed RPC client fixture. */
export const getSymbol = route(
  "getSymbol",
  forAnalysis(({ request }) => {
    const q = new URL(request.url).searchParams;
    const { pr } = seedNow("analysis") as AnalysisSummary;
    const path = "src/rpc/client.rs";
    const base = q.get("side") === "base";
    const found =
      q.get("path") === path &&
      (base || q.get("side") === "head") &&
      ((q.get("line") === (base ? "54" : "95") && q.get("column") === (base ? "24" : "28")) ||
        (q.get("line") === (base ? "174" : "113") && q.get("column") === "7"));
    return HttpResponse.json<SymbolResponse>({
      commit: q.get("side") === "base" ? pr.base_sha : pr.head_sha,
      repository: pr.repo,
      precise: found,
      candidates: found
        ? [
            {
              path,
              line: base ? 174 : 113,
              column: 7,
              label: "RpcClient::build_request",
              signature: "fn build_request(&self, req: &Request) -> Result<HttpRequest, RpcError>",
              documentation: "Builds the HTTP request for `req`: URL, headers, body.",
              in_files: true,
            },
          ]
        : [],
    });
  }),
);
