package notify

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"

	"github.com/maxbengtzen/masto-rss/internal/logx"
)

type request struct {
	Path string
	Auth string
	Type string
	Body map[string]any
	Raw  string
}

// fake is both signal-cli-rest-api and ntfy. ntfyStatus is what ntfy answers.
func fake(t *testing.T, ntfyStatus int) (*httptest.Server, func() []request) {
	var mu sync.Mutex
	var got []request
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		raw, _ := io.ReadAll(r.Body)
		req := request{Path: r.URL.Path, Auth: r.Header.Get("Authorization"), Type: r.Header.Get("Content-Type"), Raw: string(raw)}
		json.Unmarshal(raw, &req.Body)
		mu.Lock()
		got = append(got, req)
		mu.Unlock()
		if r.URL.Path == "/" && ntfyStatus != 0 {
			w.WriteHeader(ntfyStatus)
			w.Write([]byte(`{"error":"forbidden"}`))
			return
		}
		w.WriteHeader(201)
	}))
	t.Cleanup(srv.Close)
	return srv, func() []request {
		mu.Lock()
		defer mu.Unlock()
		return append([]request(nil), got...)
	}
}

func byPath(reqs []request) map[string]request {
	m := map[string]request{}
	for _, r := range reqs {
		m[r.Path] = r
	}
	return m
}

var message = Message{Text: "nyheter: the feed works again åäö <&>", Priority: High, Tags: []string{"warning"}, Click: "https://example.com/a?b=1&c=2"}

func TestChannels(t *testing.T) {
	for _, c := range []struct {
		name         string
		signal, ntfy bool
		wantPaths    []string
	}{
		{"both", true, true, []string{"/", "/v2/send"}},
		{"only ntfy", false, true, []string{"/"}},
		{"only Signal", true, false, []string{"/v2/send"}},
		{"neither", false, false, nil},
	} {
		t.Run(c.name, func(t *testing.T) {
			srv, requests := fake(t, 0)
			var log bytes.Buffer
			n := &Notifier{Log: &logx.Logger{Out: &log}}
			if c.signal {
				n.URL, n.Number = srv.URL, "+46700000000"
			}
			if c.ntfy {
				n.NtfyURL, n.NtfyToken, n.NtfyTopic = srv.URL, "tk_invented", "masto-rss"
			}
			n.Send(message)
			n.Wait()
			got := byPath(requests())
			if len(got) != len(c.wantPaths) {
				t.Fatalf("got %+v, want paths %v", got, c.wantPaths)
			}
			for _, p := range c.wantPaths {
				if _, ok := got[p]; !ok {
					t.Errorf("no request to %s: %+v", p, got)
				}
			}
			if r, ok := got["/v2/send"]; ok {
				if r.Auth != "" || r.Body["message"] != "masto-rss: "+message.Text || r.Body["number"] != "+46700000000" {
					t.Errorf("Signal: %+v", r)
				}
			}
			if r, ok := got["/"]; ok {
				want := map[string]any{"topic": "masto-rss", "title": "masto-rss", "message": message.Text, "priority": float64(4),
					"tags": []any{"warning"}, "click": message.Click}
				if r.Auth != "Bearer tk_invented" || r.Type != "application/json" || !equalJSON(r.Body, want) {
					t.Errorf("ntfy: %+v", r)
				}
				if !strings.Contains(r.Raw, "åäö <&>") || !strings.Contains(r.Raw, "?b=1&c=2") {
					t.Errorf("ntfy body should not be escaped: %s", r.Raw)
				}
			}
			if log.Len() != 0 {
				t.Errorf("log: %s", log.String())
			}
		})
	}
}

func equalJSON(a, b map[string]any) bool {
	x, _ := json.Marshal(a)
	y, _ := json.Marshal(b)
	return bytes.Equal(x, y)
}

func TestNtfyOmitsEmptyFields(t *testing.T) {
	srv, requests := fake(t, 0)
	n := &Notifier{NtfyURL: srv.URL, NtfyToken: "tk_invented", NtfyTopic: "masto-rss", Log: &logx.Logger{Out: io.Discard}}
	n.Send(Message{Text: "hello"})
	n.Wait()
	got := requests()
	if len(got) != 1 || !equalJSON(got[0].Body, map[string]any{"topic": "masto-rss", "title": "masto-rss", "message": "hello"}) {
		t.Errorf("got %+v", got)
	}
}

func TestNtfyFailureDoesNotStopSignal(t *testing.T) {
	srv, requests := fake(t, 403)
	var log bytes.Buffer
	n := &Notifier{URL: srv.URL, Number: "+46700000000", NtfyURL: srv.URL, NtfyToken: "tk_invented", NtfyTopic: "masto-rss", Log: &logx.Logger{Out: &log}}
	n.Send(message)
	n.Wait()
	if got := byPath(requests()); len(got) != 2 {
		t.Errorf("got %+v", got)
	}
	out := log.String()
	if !strings.Contains(out, "Could not send ntfy notification: Error: HTTP 403") || strings.Contains(out, "Signal") {
		t.Errorf("log: %s", out)
	}
	if strings.Contains(out, "tk_invented") {
		t.Errorf("the token must not be logged: %s", out)
	}
}

func TestUnreachable(t *testing.T) {
	var log bytes.Buffer
	n := &Notifier{NtfyURL: "http://127.0.0.1:1", NtfyToken: "tk_invented", NtfyTopic: "masto-rss", Log: &logx.Logger{Out: &log}}
	n.Send(message)
	n.Wait()
	if out := log.String(); !strings.Contains(out, "Could not send ntfy notification: TypeError: fetch failed") || strings.Contains(out, "tk_invented") {
		t.Errorf("log: %s", out)
	}
}

func TestDryRun(t *testing.T) {
	srv, requests := fake(t, 0)
	var log bytes.Buffer
	n := &Notifier{NtfyURL: srv.URL, NtfyToken: "tk_invented", NtfyTopic: "masto-rss", DryRun: true, Log: &logx.Logger{Out: &log}}
	n.Send(Message{Text: "hello"})
	n.Wait()
	if len(requests()) != 0 || !strings.Contains(log.String(), "[dry run] would notify: masto-rss: hello") {
		t.Errorf("requests %+v, log %s", requests(), log.String())
	}
}
