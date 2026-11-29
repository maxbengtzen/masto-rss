// Package notify sends notifications via signal-cli-rest-api, to the number itself, and via ntfy, to
// a topic. Each channel is on by itself: Signal if SIGNAL_API_URL and SIGNAL_NUMBER are set, ntfy if
// NTFY_URL and NTFY_TOKEN are set. A notification must never bring anything down, and in dry run
// nothing is sent.
package notify

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"sync"
	"time"

	"github.com/maxbengtzen/masto-rss/internal/js"
	"github.com/maxbengtzen/masto-rss/internal/logx"
	"github.com/maxbengtzen/masto-rss/internal/netx"
)

// High is ntfy's priority for problems that need attention; 0 is ntfy's default.
const High = 4

// Message is one notification. Signal only gets the text; ntfy also gets the priority, the tags
// (emoji short codes) and the link opened when the notification is tapped.
type Message struct {
	Text     string
	Priority int
	Tags     []string
	Click    string
}

// Notifier sends notifications in the background.
type Notifier struct {
	// URL and Number are signal-cli-rest-api and the number it sends from and to.
	URL    string
	Number string
	// NtfyURL, NtfyToken and NtfyTopic are the ntfy server, an access token and the topic.
	NtfyURL   string
	NtfyToken string
	NtfyTopic string
	DryRun    bool
	HTTP      *http.Client
	Log       *logx.Logger

	wg sync.WaitGroup
}

// Send sends the message without waiting for the response.
func (n *Notifier) Send(m Message) {
	text := "masto-rss: " + m.Text
	signal := n.URL != "" && n.Number != ""
	ntfy := n.NtfyURL != "" && n.NtfyToken != ""
	if !signal && !ntfy {
		return
	}
	if n.DryRun {
		n.Log.Printf("[dry run] would notify: %s", text)
		return
	}
	if signal {
		n.background("Signal", func() error { return n.sendSignal(text) })
	}
	if ntfy {
		n.background("ntfy", func() error { return n.sendNtfy(m) })
	}
}

// Wait waits until all notifications have been sent (or given up).
func (n *Notifier) Wait() { n.wg.Wait() }

func (n *Notifier) background(channel string, send func() error) {
	n.wg.Add(1)
	go func() {
		defer n.wg.Done()
		if err := send(); err != nil {
			n.Log.Printf("Could not send %s notification: %s", channel, netx.Describe(err))
		}
	}()
}

func (n *Notifier) sendSignal(text string) error {
	return n.post(n.URL+"/v2/send", "", map[string]any{"message": text, "number": n.Number, "recipients": []string{n.Number}})
}

// sendNtfy publishes as JSON, so that the title and the text can hold any UTF-8.
func (n *Notifier) sendNtfy(m Message) error {
	body := map[string]any{"topic": n.NtfyTopic, "title": "masto-rss", "message": m.Text}
	if m.Priority != 0 {
		body["priority"] = m.Priority
	}
	if len(m.Tags) > 0 {
		body["tags"] = m.Tags
	}
	if m.Click != "" {
		body["click"] = m.Click
	}
	return n.post(n.NtfyURL+"/", n.NtfyToken, body)
}

func (n *Notifier) post(url, token string, payload map[string]any) error {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	var body bytes.Buffer
	enc := json.NewEncoder(&body)
	enc.SetEscapeHTML(false)
	enc.Encode(payload)
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, url, bytes.NewReader(bytes.TrimRight(body.Bytes(), "\n")))
	if err != nil {
		return netx.FetchError(err)
	}
	req.Header.Set("Content-Type", "application/json")
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	client := n.HTTP
	if client == nil {
		client = http.DefaultClient
	}
	res, err := client.Do(req)
	if err != nil {
		return netx.FetchError(err)
	}
	defer res.Body.Close()
	if res.StatusCode < 200 || res.StatusCode > 299 {
		b, _ := io.ReadAll(res.Body)
		return netx.Errorf("%s", fmt.Sprintf("HTTP %d %s", res.StatusCode, js.Slice16(string(b), 0, 200)))
	}
	return nil
}
