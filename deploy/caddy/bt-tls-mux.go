package main

import (
	"io"
	"log"
	"net"
	"os"
	"sync"
	"time"
)

func envOr(key, fallback string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return fallback
}

func closeWrite(c net.Conn) {
	if tc, ok := c.(*net.TCPConn); ok {
		_ = tc.CloseWrite()
	}
}

func handle(client net.Conn, btTarget, tlsTarget string) {
	defer client.Close()

	_ = client.SetReadDeadline(time.Now().Add(5 * time.Second))
	var first [1]byte
	if _, err := io.ReadFull(client, first[:]); err != nil {
		return
	}
	_ = client.SetReadDeadline(time.Time{})

	target := tlsTarget
	if first[0] == 0x13 {
		target = btTarget
	}

	upstream, err := net.DialTimeout("tcp", target, 5*time.Second)
	if err != nil {
		return
	}
	defer upstream.Close()

	if _, err := upstream.Write(first[:]); err != nil {
		return
	}

	var wg sync.WaitGroup
	wg.Add(2)
	go func() {
		defer wg.Done()
		_, _ = io.Copy(upstream, client)
		closeWrite(upstream)
	}()
	go func() {
		defer wg.Done()
		_, _ = io.Copy(client, upstream)
		closeWrite(client)
	}()
	wg.Wait()
}

const (
	maxConcurrentConns = 1024
	acceptErrorBackoff = 50 * time.Millisecond
)

func main() {
	listenAddr := envOr("MUX_LISTEN", "0.0.0.0:443")
	btTarget := envOr("MUX_BT_TARGET", "127.0.0.1:6889")
	tlsTarget := envOr("MUX_TLS_TARGET", "127.0.0.1:8443")

	ln, err := net.Listen("tcp", listenAddr)
	if err != nil {
		log.Fatalf("bt-tls-mux listen %s: %v", listenAddr, err)
	}
	log.Printf("bt-tls-mux listening on %s (0x13 -> %s, default -> %s, max_conns=%d)", listenAddr, btTarget, tlsTarget, maxConcurrentConns)

	sem := make(chan struct{}, maxConcurrentConns)

	for {
		conn, err := ln.Accept()
		if err != nil {
			log.Printf("bt-tls-mux accept error: %v", err)
			time.Sleep(acceptErrorBackoff)
			continue
		}
		select {
		case sem <- struct{}{}:
			go func(c net.Conn) {
				defer func() { <-sem }()
				handle(c, btTarget, tlsTarget)
			}(conn)
		default:
			_ = conn.Close()
		}
	}
}
