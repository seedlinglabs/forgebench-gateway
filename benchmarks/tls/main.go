// Load driver and mock provider that can serve TLS. "certs" makes a private CA, "mock" serves, "load" drives.
package main

import (
	"bufio"
	"bytes"
	"crypto/ecdsa"
	"crypto/elliptic"
	crand "crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"encoding/pem"
	"flag"
	"fmt"
	"io"
	"math/big"
	"math/rand/v2"
	"net"
	"net/http"
	"os"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const chunks = 40

const host = "provider.test"

func must[T any](v T, err error) T {
	if err != nil {
		panic(err)
	}
	return v
}

// certs writes ca.pem, and a leaf with its intermediate, all ECDSA P-256 as large provider edges use.
func certs(dir string) {
	serial := int64(0)
	issue := func(name string, ca bool, parent *x509.Certificate, signer *ecdsa.PrivateKey) (*x509.Certificate, *ecdsa.PrivateKey, []byte) {
		serial++
		key := must(ecdsa.GenerateKey(elliptic.P256(), crand.Reader))
		t := &x509.Certificate{SerialNumber: big.NewInt(serial), Subject: pkix.Name{CommonName: name}, NotBefore: time.Now().Add(-time.Hour), NotAfter: time.Now().Add(48 * time.Hour),
			BasicConstraintsValid: true, IsCA: ca, KeyUsage: x509.KeyUsageDigitalSignature}
		if ca {
			t.KeyUsage = x509.KeyUsageCertSign | x509.KeyUsageCRLSign
		} else {
			t.DNSNames, t.ExtKeyUsage = []string{name}, []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}
		}
		if parent == nil {
			parent, signer = t, key
		}
		der := must(x509.CreateCertificate(crand.Reader, t, parent, &key.PublicKey, signer))
		return must(x509.ParseCertificate(der)), key, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der})
	}
	root, rootKey, rootPEM := issue("Benchmark test CA", true, nil, nil)
	mid, midKey, midPEM := issue("Benchmark test intermediate", true, root, rootKey)
	_, key, leafPEM := issue(host, false, mid, midKey)
	keyPEM := pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: must(x509.MarshalPKCS8PrivateKey(key))})
	for name, data := range map[string][]byte{"ca.pem": rootPEM, "server.pem": append(leafPEM, midPEM...), "server.key": keyPEM} {
		if err := os.WriteFile(dir+"/"+name, data, 0o600); err != nil {
			panic(err)
		}
	}
}

// counters are read from the plaintext admin port: connections, full and resumed handshakes, failures, requests.
var accepted, open, full, resumed, requests, h2 atomic.Int64

type listener struct{ net.Listener }

func (l listener) Accept() (net.Conn, error) {
	c, err := l.Listener.Accept()
	if err == nil {
		accepted.Add(1)
		open.Add(1)
	}
	return c, err
}

func serve(addr, admin, version, dir string, http2 bool, idle time.Duration) {
	go http.ListenAndServe(admin, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		json.NewEncoder(w).Encode(m{"accepted": accepted.Load(), "open": open.Load(), "full": full.Load(), "resumed": resumed.Load(), "requests": requests.Load(), "h2": h2.Load()})
	}))
	s := &http.Server{IdleTimeout: idle, Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		if r.ProtoMajor == 2 {
			h2.Add(1)
		}
		http.DefaultServeMux.ServeHTTP(w, r)
	}), ConnState: func(_ net.Conn, st http.ConnState) {
		if st == http.StateClosed || st == http.StateHijacked {
			open.Add(-1)
		}
	}}
	l := listener{must(net.Listen("tcp", addr))}
	if version == "" {
		panic(s.Serve(l))
	}
	v := map[string]uint16{"1.2": tls.VersionTLS12, "1.3": tls.VersionTLS13}[version]
	if v == 0 {
		panic("TLS version must be 1.2 or 1.3")
	}
	s.TLSConfig = &tls.Config{MinVersion: v, MaxVersion: v, VerifyConnection: func(c tls.ConnectionState) error {
		if c.DidResume {
			resumed.Add(1)
		} else {
			full.Add(1)
		}
		return nil
	}}
	if !http2 {
		s.TLSNextProto = map[string]func(*http.Server, *tls.Conn, http.Handler){}
	}
	panic(s.ServeTLS(l, dir+"/server.pem", dir+"/server.key"))
}

func mock(delay, gap time.Duration) {
	flushWrite := func(w http.ResponseWriter, s string) { io.WriteString(w, s); w.(http.Flusher).Flush() }
	http.HandleFunc("/v1/chat/completions", func(w http.ResponseWriter, r *http.Request) {
		raw, err := io.ReadAll(r.Body)
		at := time.Now()
		var q struct {
			Model    string
			Stream   bool
			Messages []json.RawMessage
			Tools    []json.RawMessage
			Options  struct{ Include_usage bool } `json:"stream_options"`
		}
		if err != nil || json.Unmarshal(raw, &q) != nil || r.Header.Get("Authorization") != "Bearer synthetic-provider" {
			http.Error(w, `{"error":{"message":"bad request"}}`, 400)
			return
		}
		usage := `{"prompt_tokens":1000,"completion_tokens":50,"total_tokens":1050}`
		if !q.Stream {
			time.Sleep(time.Until(at.Add(delay)))
			w.Header().Set("Content-Type", "application/json")
			fmt.Fprintf(w, `{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"m%dt%d"},"finish_reason":"stop"}],"usage":%s}`, len(q.Messages), len(q.Tools), usage)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(200)
		w.(http.Flusher).Flush()
		head := `data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"delta":`
		first := fmt.Sprintf(`{"role":"assistant","content":"m%dt%d "}`, len(q.Messages), len(q.Tools))
		time.Sleep(time.Until(at.Add(delay)))
		flushWrite(w, head+first+`,"finish_reason":null}]}`+"\n\n")
		for i := 1; i <= chunks; i++ {
			time.Sleep(time.Until(at.Add(delay + time.Duration(i)*gap)))
			flushWrite(w, head+`{"content":"word "},"finish_reason":null}]}`+"\n\n")
		}
		end := head + `{},"finish_reason":"stop"}]}` + "\n\n"
		if q.Options.Include_usage {
			end += `data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o-mini","choices":[],"usage":` + usage + "}\n\n"
		}
		flushWrite(w, end+"data: [DONE]\n\n")
	})
	http.HandleFunc("/v1/messages", func(w http.ResponseWriter, r *http.Request) {
		raw, err := io.ReadAll(r.Body)
		at := time.Now()
		var q struct {
			Stream   bool
			Messages []json.RawMessage
			Tools    []json.RawMessage
		}
		if err != nil || json.Unmarshal(raw, &q) != nil || r.Header.Get("X-Api-Key") != "synthetic-provider" {
			http.Error(w, `{"type":"error","error":{"type":"invalid_request_error","message":"bad request"}}`, 400)
			return
		}
		mark := fmt.Sprintf("m%dt%d ", len(q.Messages), len(q.Tools))
		model := os.Getenv("MESSAGES_MODEL")
		if !q.Stream {
			time.Sleep(time.Until(at.Add(delay)))
			w.Header().Set("Content-Type", "application/json")
			fmt.Fprintf(w, `{"id":"msg_1","type":"message","role":"assistant","model":%q,"content":[{"type":"text","text":%q}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1000,"output_tokens":50}}`, model, mark)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(200)
		w.(http.Flusher).Flush()
		ev := func(kind, body string) string { return "event: " + kind + "\ndata: {\"type\":\"" + kind + "\"" + body + "}\n\n" }
		text := func(t string) string { return ev("content_block_delta", fmt.Sprintf(`,"index":0,"delta":{"type":"text_delta","text":%q}`, t)) }
		time.Sleep(time.Until(at.Add(delay)))
		flushWrite(w, ev("message_start", fmt.Sprintf(`,"message":{"id":"msg_1","type":"message","role":"assistant","model":%q,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1000,"output_tokens":1}}`, model))+ev("content_block_start", `,"index":0,"content_block":{"type":"text","text":""}`)+text(mark))
		for i := 1; i <= chunks; i++ {
			time.Sleep(time.Until(at.Add(delay + time.Duration(i)*gap)))
			flushWrite(w, text("word "))
		}
		flushWrite(w, ev("content_block_stop", `,"index":0`)+ev("message_delta", `,"delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":50}`)+ev("message_stop", ""))
	})
}

type m = map[string]any

// body builds a multi-turn agent conversation with 18 tools, padded to size bytes.
func body(size, seed int, stream, messages bool) ([]byte, string) {
	if messages {
		return claude(size, seed, stream)
	}
	tools := []any{}
	for i := 0; i < 18; i++ {
		tools = append(tools, m{"type": "function", "function": m{"name": fmt.Sprintf("tool_%d", i), "description": strings.Repeat("Reads or edits a file in the workspace. ", 6),
			"parameters": m{"type": "object", "properties": m{"path": m{"type": "string", "description": "File path"}, "limit": m{"type": "integer"}}, "required": []string{"path"}}}})
	}
	code := "def handler(request, \"id\"):\n    return {'ok': True}  # line\n\tresult = compute(value)\n"
	msgs := []any{m{"role": "system", "content": fmt.Sprintf("You are a coding agent. Session %d.", seed)}}
	n := 20 + size/20000
	each := (size - 9000) / (n + 1)
	if each < 1 {
		each = 1
	}
	for i := 0; i < n; i++ {
		id := fmt.Sprintf("call_%d_%d", seed, i)
		text := strings.Repeat(code, each/(len(code)+7)+1)
		msgs = append(msgs, m{"role": "user", "content": fmt.Sprintf("Step %d", i)},
			m{"role": "assistant", "content": "Reading it.", "tool_calls": []any{m{"id": id, "type": "function", "function": m{"name": "tool_1", "arguments": `{"path":"a.py"}`}}}},
			m{"role": "tool", "tool_call_id": id, "content": text})
	}
	msgs = append(msgs, m{"role": "user", "content": "Continue."})
	if size < 1000 {
		msgs, tools = []any{m{"role": "user", "content": fmt.Sprintf("Say hello %d. ", seed) + strings.Repeat("word ", size/5)}}, nil
	}
	q := m{"model": os.Getenv("BENCH_MODEL"), "messages": msgs, "tools": tools, "max_tokens": 256}
	if tools == nil {
		delete(q, "tools")
	}
	if stream {
		q["stream"] = true
	}
	b, _ := json.Marshal(q)
	return b, fmt.Sprintf("m%dt%d", len(msgs), len(tools))
}

// claude builds the same conversation as Anthropic Messages, with cache markers and a signed thinking block.
func claude(size, seed int, stream bool) ([]byte, string) {
	tools := []any{}
	for i := 0; i < 18; i++ {
		tools = append(tools, m{"name": fmt.Sprintf("tool_%d", i), "description": strings.Repeat("Reads or edits a file in the workspace. ", 6),
			"input_schema": m{"type": "object", "properties": m{"path": m{"type": "string", "description": "File path"}, "limit": m{"type": "integer"}}, "required": []string{"path"}}})
	}
	code := "def handler(request, \"id\"):\n    return {'ok': True}  # line\n\tresult = compute(value)\n"
	n := 20 + size/20000
	each := max(1, (size-9000)/(n+1))
	msgs := []any{m{"role": "user", "content": "Start"}}
	for i := 0; i < n; i++ {
		id := fmt.Sprintf("toolu_%d_%d", seed, i)
		msgs = append(msgs, m{"role": "assistant", "content": []any{m{"type": "text", "text": "Reading it."}, m{"type": "tool_use", "id": id, "name": "tool_1", "input": m{"path": "a.py"}}}},
			m{"role": "user", "content": []any{m{"type": "tool_result", "tool_use_id": id, "content": strings.Repeat(code, each/(len(code)+7)+1)}}})
	}
	q := m{"model": os.Getenv("BENCH_MODEL"), "system": []any{m{"type": "text", "text": fmt.Sprintf("You are a coding agent. Session %d.", seed), "cache_control": m{"type": "ephemeral"}}}, "messages": msgs, "tools": tools, "max_tokens": 256}
	if stream {
		q["stream"] = true
	}
	b, _ := json.Marshal(q)
	return b, fmt.Sprintf("m%dt18", len(msgs))
}

func pct(v []float64, p float64) float64 {
	if len(v) == 0 {
		return -1
	}
	return v[min(len(v)-1, int(p*float64(len(v))))]
}

func main() {
	mode := os.Args[1]
	fs := flag.NewFlagSet(mode, flag.ExitOnError)
	delay := fs.Duration("delay", 100*time.Millisecond, "")
	gap := fs.Duration("gap", 5*time.Millisecond, "")
	url := fs.String("url", "", "")
	api := fs.String("api", "chat", "")
	addr := fs.String("addr", "0.0.0.0:8000", "")
	size := fs.Int("size", 66000, "")
	rate := fs.Float64("rate", 100, "")
	secs := fs.Float64("secs", 10, "")
	clients := fs.Int("clients", 100, "")
	skip := fs.Duration("skip", time.Second, "")
	burst := fs.Int("burst", 0, "")
	stream := fs.Bool("stream", true, "")
	wave := fs.Int("wave", 1, "requests that arrive together, at the same average rate")
	version := fs.String("tls", "", "1.2 or 1.3, empty for plaintext")
	dir := fs.String("certs", "", "directory with server.pem and server.key")
	http2 := fs.Bool("h2", false, "")
	idle := fs.Duration("idle", 0, "")
	admin := fs.String("admin", "127.0.0.1:9000", "")
	fs.Parse(os.Args[2:])
	if mode == "certs" {
		certs(*dir)
		return
	}
	if mode == "mock" {
		mock(*delay, *gap)
		serve(*addr, *admin, *version, *dir, *http2, *idle)
	}
	bodies := [][]byte{}
	mark := ""
	for i := 0; i < 16; i++ {
		var b []byte
		b, mark = body(*size, i, *stream, *api == "messages")
		bodies = append(bodies, b)
	}
	pool := []*http.Client{}
	for i := 0; i < *clients; i++ {
		pool = append(pool, &http.Client{Transport: &http.Transport{MaxIdleConns: 4000, MaxIdleConnsPerHost: 4000, DisableCompression: true, WriteBufferSize: 64 << 10}, Timeout: 20 * time.Second})
	}
	pick := make([]int, 100003)
	for i := range pick {
		pick[i] = i % len(pool)
		if os.Getenv("ORDER") != "fixed" {
			pick[i] = rand.IntN(len(pool))
		}
	}
	var mu sync.Mutex
	served := 0
	begin := time.Now().Add(50 * time.Millisecond)
	ttft, total, svc := []float64{}, []float64{}, []float64{}
	status, errs := map[string]int{}, map[string]int{}
	one := func(i int, start time.Time) {
		var first time.Time
		fail := ""
		req, _ := http.NewRequest("POST", *url, bytes.NewReader(bodies[i%16]))
		req.Header.Set("Content-Type", "application/json")
		if *api == "messages" {
			req.Header.Set("X-Api-Key", os.Getenv("BENCH_TOKEN"))
			req.Header.Set("Anthropic-Version", "2023-06-01")
		} else {
			req.Header.Set("Authorization", "Bearer "+os.Getenv("BENCH_TOKEN"))
		}
		code, sent := 0, time.Now()
		r, err := pool[pick[i%len(pick)]].Do(req)
		if err != nil {
			fail = "transport"
		} else {
			code = r.StatusCode
			if code != 200 {
				b, _ := io.ReadAll(r.Body)
				fail = string(b[:min(len(b), 160)])
			} else if !*stream {
				b, e := io.ReadAll(r.Body)
				first = time.Now()
				if e != nil || !bytes.Contains(b, []byte(mark)) {
					fail = "body"
				}
			} else {
				words, done, ok := 0, false, false
				s := bufio.NewReaderSize(r.Body, 32<<10)
				for {
					line, e := s.ReadSlice('\n')
					if bytes.Contains(line, []byte(mark)) {
						first, ok = time.Now(), true
					} else if bytes.Contains(line, []byte("word ")) {
						words++
					} else if bytes.Contains(line, []byte("[DONE]")) || bytes.HasPrefix(line, []byte("data:")) && bytes.Contains(line, []byte("message_stop")) {
						done = true
					}
					if e != nil {
						break
					}
				}
				if !ok || !done || words != chunks {
					fail = fmt.Sprintf("stream ok=%v done=%v words=%d", ok, done, words)
				}
			}
			r.Body.Close()
		}
		end := time.Now()
		mu.Lock()
		status[fmt.Sprint(code)]++
		if fail != "" {
			errs[fail]++
		} else if served++; *burst > 0 || start.Sub(begin) >= *skip {
			ttft = append(ttft, first.Sub(start).Seconds()*1000)
			svc = append(svc, first.Sub(sent).Seconds()*1000)
			total = append(total, end.Sub(start).Seconds()*1000)
		}
		mu.Unlock()
	}
	var wg sync.WaitGroup
	n := int(*rate * *secs)
	if *burst > 0 {
		n = *burst
	}
	for i := 0; i < n; i++ {
		at := begin
		if *burst == 0 {
			at = begin.Add(time.Duration(float64(i / *wave * *wave) / *rate * 1e9))
		}
		time.Sleep(time.Until(at))
		wg.Add(1)
		go func() { defer wg.Done(); one(i, at) }()
	}
	wg.Wait()
	sort.Float64s(ttft)
	sort.Float64s(total)
	sort.Float64s(svc)
	base := delay.Seconds() * 1000
	stream_ms := 0.0
	if *stream {
		stream_ms = gap.Seconds() * 1000 * chunks
	}
	json.NewEncoder(os.Stdout).Encode(m{"sent": n, "ok": served, "status": status, "errors": errs, "bytes": len(bodies[0]), "elapsed": time.Since(begin).Seconds(),
		"ttft_added": m{"p50": pct(ttft, .5) - base, "p90": pct(ttft, .9) - base, "p99": pct(ttft, .99) - base},
		"from_send":  m{"p50": pct(svc, .5) - base, "p90": pct(svc, .9) - base, "p99": pct(svc, .99) - base},
		"total_added": m{"p50": pct(total, .5) - base - stream_ms, "p90": pct(total, .9) - base - stream_ms, "p99": pct(total, .99) - base - stream_ms}})
}
