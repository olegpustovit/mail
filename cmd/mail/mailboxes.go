package main

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"strings"

	"github.com/olegpustovit/mail/internal/mailmcp"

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

type mcpAccountResolver struct {
	service *auth.Service
	open    func(ctx context.Context, box auth.Mailbox) (mailmcp.Dependencies, error)
}

func (r mcpAccountResolver) mailboxes(ctx context.Context) ([]auth.Mailbox, string, error) {
	owner, _ := ctx.Value(principalKey{}).(string)
	if owner == "" {
		return nil, "", auth.ErrUnauthorized
	}
	boxes, err := r.service.Mailboxes(ctx, owner)
	return boxes, owner, err
}

func (r mcpAccountResolver) ListMailboxes(ctx context.Context) ([]mailmcp.MailboxInfo, error) {
	boxes, owner, err := r.mailboxes(ctx)
	if err != nil {
		return nil, err
	}
	result := make([]mailmcp.MailboxInfo, 0, len(boxes))
	for _, box := range boxes {
		result = append(result, mailmcp.MailboxInfo{Address: box.Address, Provider: string(box.Provider), Primary: box.Scope == owner})
	}
	return result, nil
}

func (r mcpAccountResolver) ResolveMailbox(ctx context.Context, address string) (mailmcp.Dependencies, error) {
	boxes, _, err := r.mailboxes(ctx)
	if err != nil {
		return mailmcp.Dependencies{}, err
	}
	// The legacy primary is first in the service's ordering.
	for _, box := range boxes {
		if address == "" || strings.EqualFold(box.Address, address) {
			deps, err := r.open(ctx, box)
			if err != nil {
				return mailmcp.Dependencies{}, err
			}
			deps.FromEmail, deps.Provider = box.Address, string(box.Provider)
			return deps, nil
		}
	}
	return mailmcp.Dependencies{}, mailmcp.ErrMailboxNotFound
}
