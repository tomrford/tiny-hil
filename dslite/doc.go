// Package dslite is a client for the debug server (DSLite) shipped with TI
// Code Composer Studio 20 and later.
//
// DSLite started without arguments prints {"port":N} on stdout and serves a
// JSON protocol over a websocket on 127.0.0.1:N:
//
//	request  {"id":n,"command":"a.b","data":[args...]}
//	reply    {"response":n,"data":...} or {"error":n,"data":{"message":...}}
//	event    {"event":"name","data":...}
//
// Integers that do not fit a JSON double arrive as "!bi:<decimal>" strings.
// The root connection configures a target from a .ccxml file; each debuggable
// core is then served on its own connection, obtained with createSubModule.
//
// Requests on a Conn are pipelined: concurrent calls are written as they
// arrive and matched to replies by id. While a target runs, a single memory
// access has several milliseconds of latency but pipelined accesses complete
// roughly every millisecond, so callers should issue independent accesses
// concurrently.
package dslite
