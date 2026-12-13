import { HttpResponse } from "msw";
import type { MeResponse } from "../../api/generated/types";
import { seedNow } from "../fixtures";
import { scenario } from "../scenarios";
import { route } from "./common";

// Set by `POST /auth/logout` until the mocks are reset (tests) or the page reloads.
let signedOut = false;

/** Signed in again (tests). */
export function resetSignOut(): void {
  signedOut = false;
}

/** `GET /api/v1/me`: the signed-in fixture user with its CSRF token (scenario `signed-out`, or after logout: nobody). */
export const getMe = route("getMe", () => {
  const me = signedOut
    ? { user: null, csrf_token: null }
    : (scenario().me?.() ?? (seedNow("me") as MeResponse));
  return HttpResponse.json(me, me.user ? { headers: { "X-Stream-Reader": "fixture-stream" } } : undefined);
});

/** `POST /auth/logout`: ends the mock session. */
export const authLogout = route("authLogout", () => {
  signedOut = true;
  return new HttpResponse(null, { status: 204 });
});
