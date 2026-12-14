import { useNavigate } from "react-router";
import { errorText } from "../../api/client";
import { useReviewSession } from "../../api/queries";
import { useCarryOvers } from "../../api/review-loop";
import { useNow } from "../../app/now";
import { CarryOvers } from "../../components/comments/CarryOvers";
import { SignInCard } from "../../components/sign-in/SignInCard";
import { StatusMessage } from "../../components/status/StatusMessage";
import { ALL_CARRY_OVERS_PATH } from "../pr/paths";

/** V5 `/comments/carry-overs`: all pull requests. */
export function AllCarryOversScreen() {
  const { me, reader } = useReviewSession();
  const page = useCarryOvers(null, reader?.sessionScope);
  const navigate = useNavigate();
  const now = new Date(useNow());
  if (me.isError) return <StatusMessage kind="error">{errorText(me.error)}</StatusMessage>;
  if (me.isSuccess && !me.data.user) return <SignInCard loginHref="/auth/github/login" />;
  return (
    <div className="grid gap-3">
      <h1 className="m-0 text-xl font-bold">Carry-overs on all pull requests</h1>
      {page.isError && <StatusMessage kind="error">{errorText(page.error)}</StatusMessage>}
      {page.isPending && <StatusMessage kind="loading">Loading the carry-overs…</StatusMessage>}
      {page.data && (
        <CarryOvers
          page={page.data}
          scope="all"
          prHref={null}
          allHref={ALL_CARRY_OVERS_PATH}
          onNavigate={(href) => void navigate(href)}
          now={now}
        />
      )}
    </div>
  );
}
