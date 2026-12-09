// Package mailprovider identifies the hosted mail transports supported by this application.
package mailprovider

// Provider selects the transport independently of the account's email domain.
type Provider string

const (
	ICloud Provider = "icloud"
	Gmail  Provider = "gmail"
)

// IMAPHost returns the fixed implicit-TLS host, or an empty string for an unsupported provider.
func (p Provider) IMAPHost() string {
	switch p {
	case ICloud:
		return "imap.mail.me.com"
	case Gmail:
		return "imap.gmail.com"
	default:
		return ""
	}
}

// SMTPHost returns the fixed STARTTLS host, or an empty string for an unsupported provider.
func (p Provider) SMTPHost() string {
	switch p {
	case ICloud:
		return "smtp.mail.me.com"
	case Gmail:
		return "smtp.gmail.com"
	default:
		return ""
	}
}
