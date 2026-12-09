package mailprovider

import "testing"

func TestFixedTransportHosts(t *testing.T) {
	for _, tc := range []struct {
		provider           Provider
		imapHost, smtpHost string
	}{
		{ICloud, "imap.mail.me.com", "smtp.mail.me.com"},
		{Gmail, "imap.gmail.com", "smtp.gmail.com"},
		{Provider("example.test"), "", ""},
	} {
		if got := tc.provider.IMAPHost(); got != tc.imapHost {
			t.Errorf("%q IMAP host = %q, want %q", tc.provider, got, tc.imapHost)
		}
		if got := tc.provider.SMTPHost(); got != tc.smtpHost {
			t.Errorf("%q SMTP host = %q, want %q", tc.provider, got, tc.smtpHost)
		}
	}
}
