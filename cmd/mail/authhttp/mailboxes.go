package authhttp

import (
	"context"
	"crypto/sha256"
	"errors"
	"net/http"
	"net/mail"
	"strings"
	"time"

	"github.com/olegpustovit/mail/imap"
	"github.com/olegpustovit/mail/internal/components/auth"
	"github.com/olegpustovit/mail/internal/mailprovider"
)

func (h *Handler) me(w http.ResponseWriter, r *http.Request) {
	owner, err := h.Session(r)
	if err != nil {
		fail(w, 401, "login_required")
		return
	}
	boxes, err := h.s.Mailboxes(r.Context(), owner)
	if err != nil {
		fail(w, 500, "account_unavailable")
		return
	}
	result := struct {
		Email       string         `json:"email"`
		Connected   bool           `json:"connected"`
		ICloudEmail string         `json:"icloud_email"`
		Mailbox     *auth.Mailbox  `json:"mailbox,omitempty"`
		Mailboxes   []auth.Mailbox `json:"mailboxes"`
	}{Email: owner, Connected: len(boxes) > 0, Mailboxes: boxes}
	if len(boxes) > 0 {
		result.Mailbox = &boxes[0]
	}
	for i, box := range boxes {
		if box.Scope == owner {
			result.ICloudEmail = box.Address
		}
		if box.Address == r.Header.Get("X-Mail-Account") {
			result.Mailbox = &boxes[i]
		}
	}
	jsonResponse(w, 200, result)
}

func (h *Handler) lockMailbox(owner string) func() {
	sum := sha256.Sum256([]byte(owner))
	lock := &h.mailboxLocks[int(sum[0])%len(h.mailboxLocks)]
	lock.Lock()
	return lock.Unlock
}

func (h *Handler) linkMailbox(w http.ResponseWriter, r *http.Request) {
	if !h.origin(r) {
		fail(w, 403, "invalid_origin")
		return
	}
	owner, err := h.Session(r)
	if err != nil {
		fail(w, 401, "login_required")
		return
	}
	if r.Header.Get("X-Mail-Owner") != owner {
		fail(w, 403, "account_changed_reload_before_retrying")
		return
	}
	var input struct {
		Email    string                `json:"email"`
		Password string                `json:"password"`
		Provider mailprovider.Provider `json:"provider"`
	}
	if decode(w, r, &input) != nil {
		fail(w, 400, "invalid_json")
		return
	}
	if input.Provider != mailprovider.ICloud && input.Provider != mailprovider.Gmail {
		fail(w, 400, "unsupported_mailbox_provider")
		return
	}
	input.Email = strings.TrimSpace(input.Email)
	address, err := mail.ParseAddress(input.Email)
	if err != nil || address.Address != input.Email || strings.ContainsAny(input.Email, "\r\n") || len(input.Password) < 8 || len(input.Password) > 256 {
		fail(w, 400, "valid_email_and_app_specific_password_required")
		return
	}
	if input.Provider == mailprovider.Gmail {
		input.Email = strings.ToLower(input.Email)
		input.Password = strings.Join(strings.Fields(input.Password), "")
		if len(input.Password) != 16 {
			fail(w, 400, "gmail_app_password_must_be_16_characters")
			return
		}
	}
	unlock := h.lockMailbox(owner)
	defer unlock()
	boxes, err := h.s.Mailboxes(r.Context(), owner)
	if err != nil {
		fail(w, 500, "account_unavailable")
		return
	}
	var scope string
	hasICloud := false
	expectedAddress := r.Header.Get("X-Mail-Account")
	expectedID := r.Header.Get("X-Mail-Mailbox")
	for _, box := range boxes {
		hasICloud = hasICloud || box.Provider == mailprovider.ICloud
		if !strings.EqualFold(input.Email, box.Address) {
			continue
		}
		if box.Provider != input.Provider {
			fail(w, 409, "mailbox_already_linked_to_another_provider")
			return
		}
		if expectedAddress == "" {
			fail(w, 409, "mailbox_already_linked")
			return
		}
		if expectedAddress == box.Address && expectedID == box.ID {
			scope, input.Email = box.Scope, box.Address
		}
		break
	}
	if (expectedAddress != "" || expectedID != "") && scope == "" {
		fail(w, 404, "mailbox_not_found")
		return
	}
	createPrimary := scope == "" && input.Provider == mailprovider.ICloud && !hasICloud
	if createPrimary {
		scope = owner
	}
	if err := h.validateMailbox(r.Context(), scope, input.Provider, input.Email, input.Password); err != nil {
		if input.Provider == mailprovider.Gmail {
			fail(w, 400, "gmail_login_failed_check_app_password")
		} else {
			fail(w, 400, "icloud_login_failed_check_app_specific_password")
		}
		return
	}
	switch {
	case createPrimary:
		err = h.s.CreatePrimaryAccount(r.Context(), owner, input.Email, input.Password)
	case scope == owner:
		err = h.s.SaveAccount(r.Context(), owner, input.Email, input.Password)
	default:
		scope, err = h.s.SaveMailbox(r.Context(), owner, input.Email, input.Provider, input.Password)
	}
	if errors.Is(err, auth.ErrPrimaryAccountExists) {
		fail(w, 409, "mailbox_already_linked")
		return
	}
	if errors.Is(err, auth.ErrMailboxProvider) {
		fail(w, 409, "mailbox_already_linked_to_another_provider")
		return
	}
	if err != nil {
		fail(w, 500, "account_update_failed")
		return
	}
	w.Header().Set("X-Mail-Account", input.Email)
	h.finishMailboxChange(w, r, scope, false)
}

func (h *Handler) unlinkMailbox(w http.ResponseWriter, r *http.Request) {
	if !h.origin(r) {
		fail(w, 403, "invalid_origin")
		return
	}
	owner, err := h.Session(r)
	if err != nil {
		fail(w, 401, "login_required")
		return
	}
	if r.Header.Get("X-Mail-Owner") != owner {
		fail(w, 403, "account_changed_reload_before_retrying")
		return
	}
	unlock := h.lockMailbox(owner)
	defer unlock()
	box, err := h.s.Mailbox(r.Context(), owner, r.Header.Get("X-Mail-Account"))
	if errors.Is(err, auth.ErrMailboxNotFound) || (err == nil && box.ID != r.Header.Get("X-Mail-Mailbox")) {
		fail(w, 404, "mailbox_not_found")
		return
	}
	if err == nil {
		err = h.s.DeleteMailbox(r.Context(), owner, box)
	}
	if errors.Is(err, auth.ErrMailboxNotFound) {
		fail(w, 404, "mailbox_not_found")
		return
	}
	if err != nil {
		fail(w, 500, "account_update_failed")
		return
	}
	h.finishMailboxChange(w, r, box.Scope, true)
}

func (h *Handler) validateMailbox(ctx context.Context, scope string, provider mailprovider.Provider, address, password string) error {
	if h.ValidateMailbox != nil {
		return h.ValidateMailbox(ctx, scope, provider, address, password)
	}
	if provider == mailprovider.ICloud && h.ValidateAccount != nil {
		return h.ValidateAccount(ctx, scope, address, password)
	}
	client, err := imap.NewClientForProvider(ctx, provider, address, password)
	if err != nil {
		return err
	}
	_, err = client.ListFolders(ctx)
	return errors.Join(err, client.Close())
}

func (h *Handler) finishMailboxChange(w http.ResponseWriter, r *http.Request, scope string, disconnect bool) {
	if h.InvalidateAccount != nil {
		// The credential change has committed. Finish updating sync if the browser leaves.
		ctx, cancel := context.WithTimeout(context.WithoutCancel(r.Context()), 30*time.Second)
		defer cancel()
		if err := h.InvalidateAccount(ctx, scope, disconnect); err != nil {
			fail(w, 500, "account_update_failed")
			return
		}
	}
	w.WriteHeader(204)
}
