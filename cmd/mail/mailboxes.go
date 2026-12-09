package main

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"

	"github.com/olegpustovit/mail/internal/components/auth"
)

func requestMailboxScope(ctx context.Context) string {
	if scope, ok := ctx.Value(mailboxScopeKey{}).(string); ok {
		return scope
	}
	owner, _ := ctx.Value(principalKey{}).(string)
	return owner
}

// Browser requests select only mailboxes linked to their authenticated owner.
// Calls through MCP continue to use the original account scope.
func bindBrowserMailbox(service *auth.Service, next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		owner, _ := r.Context().Value(principalKey{}).(string)
		if owner == "" || r.Header.Get("X-Mail-Owner") != owner {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusForbidden)
			_ = json.NewEncoder(w).Encode(map[string]string{"error": "account_changed_reload_before_retrying"})
			return
		}
		box, err := service.Mailbox(r.Context(), owner, r.Header.Get("X-Mail-Account"))
		if err != nil || box.ID != r.Header.Get("X-Mail-Mailbox") {
			w.Header().Set("Content-Type", "application/json")
			if err == nil || errors.Is(err, auth.ErrMailboxNotFound) {
				w.Header().Set("X-Mail-Account-Changed", "1")
				w.WriteHeader(http.StatusConflict)
				_ = json.NewEncoder(w).Encode(map[string]string{"error": "account_changed_reload_before_retrying"})
			} else {
				w.WriteHeader(http.StatusServiceUnavailable)
				_ = json.NewEncoder(w).Encode(map[string]string{"error": "account_unavailable"})
			}
			return
		}
		ctx := context.WithValue(r.Context(), mailboxScopeKey{}, box.Scope)
		next.ServeHTTP(w, r.WithContext(ctx))
	})
}
