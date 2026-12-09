package main

import (
	"context"
	"encoding/base64"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/olegpustovit/mail/internal/components/auth"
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
