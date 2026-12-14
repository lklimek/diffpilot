import type { RepoRef } from "../api/generated/types";

/** GitHub logins include Enterprise Managed User account names. */
export const GITHUB_LOGIN = /^[A-Za-z0-9_-]{1,39}$/;

/** Mirrors the HTTP contract's RepoRef::has_valid_names. */
export const validRepo = (repo: RepoRef) =>
  GITHUB_LOGIN.test(repo.owner) &&
  /^[A-Za-z0-9._-]{1,100}$/.test(repo.name) &&
  repo.name !== "." &&
  repo.name !== "..";
