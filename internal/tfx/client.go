// Package tfx is a small client for the tfx index server (see ../../idx).
//
// treefx contains no parser. The Rust `tfx serve` process owns indexing, file
// watching and queries; this package only speaks its HTTP/JSON API.
package tfx

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"
)

// DefaultURL is where treefx expects the tfx server.
const DefaultURL = "http://127.0.0.1:7421"

// Client calls the tfx server.
type Client struct {
	BaseURL string
	HTTP    *http.Client
	poll    *http.Client // no overall timeout: long-polls
}

// New returns a client. An empty baseURL means DefaultURL.
func New(baseURL string) *Client {
	if baseURL == "" {
		baseURL = DefaultURL
	}
	return &Client{
		BaseURL: strings.TrimRight(baseURL, "/"),
		HTTP:    &http.Client{Timeout: 60 * time.Second},
		poll:    &http.Client{},
	}
}

// Error is an error status returned by the server.
type Error struct {
	Status  int
	Message string
}

func (e *Error) Error() string { return e.Message }

func (c *Client) do(ctx context.Context, hc *http.Client, method, path string, q url.Values, body any, out any) error {
	u := c.BaseURL + path
	if len(q) > 0 {
		u += "?" + q.Encode()
	}
	var rd io.Reader
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			return err
		}
		rd = bytes.NewReader(b)
	}
	req, err := http.NewRequestWithContext(ctx, method, u, rd)
	if err != nil {
		return err
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := hc.Do(req)
	if err != nil {
		return fmt.Errorf("tfx server unreachable at %s: %w", c.BaseURL, err)
	}
	defer resp.Body.Close()
	raw, err := io.ReadAll(resp.Body)
	if err != nil {
		return err
	}
	if resp.StatusCode >= 400 {
		var e struct {
			Error string `json:"error"`
		}
		msg := strings.TrimSpace(string(raw))
		if json.Unmarshal(raw, &e) == nil && e.Error != "" {
			msg = e.Error
		}
		return &Error{Status: resp.StatusCode, Message: msg}
	}
	if out == nil {
		return nil
	}
	if err := json.Unmarshal(raw, out); err != nil {
		return fmt.Errorf("%s: decode: %w", path, err)
	}
	return nil
}

// Get fetches path with query parameters q.
func (c *Client) Get(ctx context.Context, path string, q url.Values, out any) error {
	return c.do(ctx, c.HTTP, http.MethodGet, path, q, nil, out)
}

// Post sends a JSON body.
func (c *Client) Post(ctx context.Context, path string, body, out any) error {
	return c.do(ctx, c.HTTP, http.MethodPost, path, nil, body, out)
}

// PostLong is Post without the client's overall timeout, for requests that wait on
// slow work (a language server loading a solution). The context bounds it.
func (c *Client) PostLong(ctx context.Context, path string, body, out any) error {
	return c.do(ctx, c.poll, http.MethodPost, path, nil, body, out)
}

// Reachable reports whether a tfx server answers at the URL.
func (c *Client) Reachable(ctx context.Context) bool {
	ctx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	var h struct {
		OK bool `json:"ok"`
	}
	return c.Get(ctx, "/v1/health", nil, &h) == nil && h.OK
}

// Event is one entry of the server's change log.
type Event struct {
	Seq  uint64          `json:"seq"`
	Kind string          `json:"kind"`
	Repo string          `json:"repo"`
	Path string          `json:"path"`
	Data json.RawMessage `json:"data"`
}

// Events long-polls for events after since. It returns the cursor to pass
// next. A zero wait returns immediately.
func (c *Client) Events(ctx context.Context, since uint64, wait time.Duration) ([]Event, uint64, error) {
	q := url.Values{"since": {strconv.FormatUint(since, 10)}, "wait": {strconv.FormatInt(wait.Milliseconds(), 10)}}
	var r struct {
		Events []Event `json:"events"`
		Next   uint64  `json:"next"`
	}
	if err := c.do(ctx, c.poll, http.MethodGet, "/v1/events", q, nil, &r); err != nil {
		return nil, since, err
	}
	return r.Events, r.Next, nil
}
