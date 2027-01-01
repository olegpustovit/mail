use super::*;

impl Service {
    fn limited(&self) -> bool {
        let mut bucket = self.limit.lock().unwrap();
        if bucket.1 == 0 || bucket.0.elapsed() >= Duration::from_secs(60) {
            *bucket = (Instant::now(), 0)
        }
        if bucket.1 >= 120 {
            return true;
        }
        bucket.1 += 1;
        false
    }
    /// Call before the mail API and UI fallback. None means this route is not auth-owned.
    pub async fn handle(
        &self,
        r: &Req<'_>,
        c: &mut Ctx,
        hooks: &impl MailboxHooks,
    ) -> Option<Reply> {
        let method = if r.method == "HEAD" { "GET" } else { r.method };
        let client = r
            .path
            .strip_prefix("/api/clients/")
            .filter(|s| !s.is_empty() && !s.contains('/'));
        let methods = match r.path {
            "/auth/verify"
            | "/api/auth/id/login"
            | "/api/auth/id/callback"
            | "/api/me"
            | "/api/clients" => "GET, HEAD",
            "/auth/login"
            | "/auth/register"
            | "/auth/resend"
            | "/auth/forgot"
            | "/auth/reset"
            | "/auth/logout"
            | "/api/auth/id/logout" => "POST",
            "/api/account" => "DELETE, PUT",
            "/api/accounts" => "DELETE, POST",
            "/api/sessions" => "DELETE, GET, HEAD",
            "/.well-known/oauth-authorization-server"
            | "/.well-known/oauth-authorization-server/mcp"
            | "/.well-known/oauth-protected-resource"
            | "/.well-known/oauth-protected-resource/mcp" => "GET, HEAD, OPTIONS",
            "/oauth/register" | "/oauth/revoke" | "/oauth/token" => "OPTIONS, POST",
            "/oauth/authorize" => "GET, HEAD, POST",
            _ if client.is_some() => "DELETE",
            _ => return None,
        };
        if !methods.split(", ").any(|s| s == method) {
            c.header("Allow", methods);
            return Some(plain(c, 405, "Method Not Allowed"));
        }
        if methods.contains("OPTIONS") {
            c.header("Access-Control-Allow-Origin", "*");
            c.header("Access-Control-Allow-Methods", "GET, POST, OPTIONS");
            c.header(
                "Access-Control-Allow-Headers",
                "Content-Type, Authorization",
            );
            if method == "OPTIONS" {
                return Some(reply(204, ""));
            }
        }
        if matches!(
            r.path,
            "/api/auth/id/login" | "/api/auth/id/callback" | "/oauth/register" | "/oauth/token"
        ) && self.limited()
        {
            c.header("Retry-After", "60");
            return Some(fail(c, 429, "rate_limited"));
        }
        Some(match r.path {
            "/auth/logout" => {
                if r.header("Origin") != Some(&self.base_url) {
                    fail(c, 403, "invalid_origin")
                } else if clear_session(r).await.is_err() {
                    fail(c, 500, "logout_failed")
                } else {
                    clear_browser(c);
                    reply(204, "")
                }
            }
            path if path.starts_with("/auth/") => json_reply(
                c,
                403,
                r#"{"code":"identity_required","error":"Sign in with Microapps ID."}"#,
            ),
            path if path.starts_with("/api/auth/id/") => self.identity(r, c).await,
            path if path.starts_with("/.well-known/") => {
                self.metadata(c, path.contains("protected-resource"))
            }
            "/oauth/register" => self.register(r, c).await,
            "/oauth/authorize" => self.authorize(r, c).await,
            "/oauth/token" => self.token(r, c).await,
            "/oauth/revoke" => match Params::form(r) {
                None => fail(c, 400, "invalid_request"),
                Some(f) => {
                    if self.revoke(f.get("token")).await.is_err() {
                        fail(c, 500, "revocation_failed")
                    } else {
                        reply(200, "")
                    }
                }
            },
            _ => {
                let wrong_origin = method != "GET" && r.header("Origin") != Some(&self.base_url);
                if !self.access_enabled()
                    && wrong_origin
                    && matches!(r.path, "/api/account" | "/api/accounts")
                {
                    return Some(fail(c, 403, "invalid_origin"));
                }
                let owner = match self.session(r).await {
                    Ok(v) => v,
                    Err(e) => return Some(access_failure(c, e)),
                };
                if matches!(r.path, "/api/account" | "/api/accounts") {
                    return Some(Box::pin(self.account(r, c, &owner, hooks)).await);
                }
                Box::pin(self.watch_access(&owner, async {
                    if wrong_origin {
                        return fail(c, 403, "invalid_origin");
                    }
                    match r.path {
                        "/api/me" => self.me(r, c, &owner).await,
                        _ if method == "DELETE" => {
                            let result = if let Some(id) = client {
                                self.disconnect(&owner, &decode(id, false).unwrap_or_default())
                                    .await
                            } else {
                                revoke_others(&owner, session_cookie(r).unwrap_or_default()).await
                            };
                            if result.is_err() {
                                fail(c, 500, "revocation_failed")
                            } else {
                                reply(204, "")
                            }
                        }
                        _ => {
                            let sessions = r.path == "/api/sessions";
                            self.list(c, &owner, if sessions { session_cookie(r) } else { None })
                                .await
                                .unwrap_or_else(|_| {
                                    fail(
                                        c,
                                        500,
                                        if sessions {
                                            "sessions_unavailable"
                                        } else {
                                            "clients_unavailable"
                                        },
                                    )
                                })
                        }
                    }
                }))
                .await
                .unwrap_or_else(|e| access_failure(c, e))
            }
        })
    }
}
async fn revoke_others(owner: &str, token: &str) -> Result<(), Error> {
    sql::revoke_other_sessions(&mut *pg::get().await?, owner, &hash(token)).await?;
    Ok(())
}
