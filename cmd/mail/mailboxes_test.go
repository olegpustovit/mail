package main

import (
	"context"
	"encoding/base64"
	"errors"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"testing"

	"github.com/olegpustovit/mail/internal/components/auth"
	"github.com/olegpustovit/mail/internal/mailmcp"
	"github.com/olegpustovit/mail/internal/mailprovider"
	"github.com/olegpustovit/mail/internal/pg/pgtest"
)

func TestBrowserMailboxBinding(t *testing.T) {
	dsn, schema := pgtest.New(t)
	ctx := t.Context()
	svc, err := auth.New(ctx, auth.Config{BaseURL: "https://mail.example.test", PostgresURI: dsn, Schema: schema, EncryptionKey: base64.StdEncoding.EncodeToString(make([]byte, 32))})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = svc.Close(context.Background()) })
	const owner, other = "first@id.example", "second@id.example"
	const gmail, legacy = "fixture@workspace.example", "fixture@icloud.example"
	if err = svc.SaveAccount(ctx, owner, legacy, "synthetic"); err != nil {
		t.Fatal(err)
	}
	firstScope, err := svc.SaveMailbox(ctx, owner, gmail, mailprovider.Gmail, "synthetic-gmail")
	if err != nil {
		t.Fatal(err)
	}
	otherScope, err := svc.SaveMailbox(ctx, other, gmail, mailprovider.Gmail, "other-synthetic-gmail")
	if err != nil {
		t.Fatal(err)
	}
	h := bindBrowserMailbox(svc, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(requestMailboxScope(r.Context())))
	}))
	for _, tc := range []struct {
		name, headerOwner, address, id, scope string
		status                                int
	}{
		{"legacy", owner, legacy, "", owner, 200},
		{"Gmail", owner, gmail, auth.MailboxID(firstScope), firstScope, 200},
		{"stale generation", owner, gmail, "previous-generation", "", 409},
		{"missing generation", owner, gmail, "", "", 409},
		{"other user's generation", owner, gmail, auth.MailboxID(otherScope), "", 409},
		{"other user's owner header", other, gmail, auth.MailboxID(otherScope), "", 403},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := httptest.NewRequest(http.MethodGet, "https://mail.example.test/api/mail/folders", nil)
			r.Header.Set("X-Mail-Owner", tc.headerOwner)
			r.Header.Set("X-Mail-Account", tc.address)
			r.Header.Set("X-Mail-Mailbox", tc.id)
			r = r.WithContext(context.WithValue(r.Context(), principalKey{}, owner))
			w := httptest.NewRecorder()
			h.ServeHTTP(w, r)
			if w.Code != tc.status || (tc.status == 200 && w.Body.String() != tc.scope) {
				t.Fatalf("incorrect mailbox binding: status %d", w.Code)
			}
		})
	}
}

func TestMCPMailboxResolverUsesOnlyAuthenticatedOwner(t *testing.T) {
	dsn, schema := pgtest.New(t)
	ctx := t.Context()
	svc, err := auth.New(ctx, auth.Config{BaseURL: "https://mail.example.test", PostgresURI: dsn, Schema: schema, EncryptionKey: base64.StdEncoding.EncodeToString(make([]byte, 32))})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = svc.Close(context.Background()) })
	const owner, other = "first@id.example", "second@id.example"
	const primary, secondary, gmail, private = "primary@icloud.example", "also@icloud.example", "workspace@gmail.example", "private@gmail.example"
	if err := svc.SaveAccount(ctx, owner, primary, "synthetic"); err != nil {
		t.Fatal(err)
	}
	link := func(owner, address string, provider mailprovider.Provider) string {
		t.Helper()
		scope, err := svc.SaveMailbox(ctx, owner, address, provider, "synthetic")
		if err != nil {
			t.Fatal(err)
		}
		return scope
	}
	icloudScope := link(owner, secondary, mailprovider.ICloud)
	gmailScope := link(owner, gmail, mailprovider.Gmail)
	otherScope := link(other, gmail, mailprovider.Gmail)
	privateScope := link(other, private, mailprovider.Gmail)
	const gmailOnly = "gmail-only@id.example"
	gmailOnlyScope := link(gmailOnly, gmail, mailprovider.Gmail)
	opened := ""
	resolver := mcpAccountResolver{service: svc, open: func(ctx context.Context, box auth.Mailbox) (mailmcp.Dependencies, error) {
		if actor, _ := ctx.Value(actorKey{}).(string); actor != "mcp:fixture" {
			t.Errorf("unexpected actor %q", actor)
		}
		opened = box.Scope
		return mailmcp.Dependencies{}, nil
	}}
	ctx = context.WithValue(ctx, actorKey{}, "mcp:fixture")
	ctx = context.WithValue(ctx, mailboxScopeKey{}, privateScope)
	if _, err := resolver.ListMailboxes(ctx); !errors.Is(err, auth.ErrUnauthorized) {
		t.Fatalf("list without principal: %v", err)
	}
	if _, err := resolver.ResolveMailbox(ctx, private); !errors.Is(err, auth.ErrUnauthorized) || opened != "" {
		t.Fatalf("resolve without principal opened %q: %v", opened, err)
	}
	ownerCtx := context.WithValue(ctx, principalKey{}, owner)
	boxes, err := resolver.ListMailboxes(ownerCtx)
	if want := []mailmcp.MailboxInfo{{Address: primary, Provider: "icloud", Primary: true}, {Address: secondary, Provider: "icloud"}, {Address: gmail, Provider: "gmail"}}; err != nil || !slices.Equal(boxes, want) {
		t.Fatalf("owner listed %+v, err=%v", boxes, err)
	}
	for _, tc := range []struct {
		principal, selector, address, scope, provider string
	}{
		{owner, "", primary, owner, "icloud"},
		{owner, strings.ToUpper(gmail), gmail, gmailScope, "gmail"},
		{owner, secondary, secondary, icloudScope, "icloud"},
		{other, "", private, privateScope, "gmail"},
		{other, gmail, gmail, otherScope, "gmail"},
		{gmailOnly, "", gmail, gmailOnlyScope, "gmail"},
	} {
		deps, err := resolver.ResolveMailbox(context.WithValue(ctx, principalKey{}, tc.principal), tc.selector)
		if err != nil || deps.FromEmail != tc.address || deps.Provider != tc.provider || opened != tc.scope {
			t.Fatalf("resolve %q for %q opened %q: %+v, %v", tc.selector, tc.principal, opened, deps, err)
		}
	}
	for _, selector := range []string{private, privateScope, otherScope} {
		opened = ""
		if _, err := resolver.ResolveMailbox(ownerCtx, selector); !errors.Is(err, mailmcp.ErrMailboxNotFound) || opened != "" {
			t.Fatalf("foreign selector %q opened %q: %v", selector, opened, err)
		}
	}
}
