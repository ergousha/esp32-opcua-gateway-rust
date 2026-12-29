package compiler

import (
	"crypto/rand"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"
)

// UUID is a 16-byte raw RFC 9562 UUID (typically UUIDv7).
type UUID [16]byte

var (
	uuidMu      sync.Mutex
	lastUUIDMs  uint64
	lastUUIDSeq uint16
)

// NewUUIDv7 mints a monotonic RFC 9562 UUIDv7 using wall-clock milliseconds
// and cryptographic randomness, with zero embedded tenant bits.
func NewUUIDv7() (UUID, error) {
	return NewUUIDv7At(time.Now().UTC())
}

// NewUUIDv7At mints an RFC 9562 UUIDv7 for timestamp t.
func NewUUIDv7At(t time.Time) (UUID, error) {
	var u UUID
	if _, err := rand.Read(u[:]); err != nil {
		return UUID{}, fmt.Errorf("reading random bytes for UUIDv7: %w", err)
	}

	ms := uint64(max(t.UnixMilli(), 0))

	uuidMu.Lock()
	if ms > lastUUIDMs {
		lastUUIDMs = ms
		lastUUIDSeq = binary.BigEndian.Uint16(u[6:8]) & 0x0fff
	} else {
		// Same or slightly regressed millisecond: increment the 12-bit rand_a
		// sub-millisecond counter so UUIDs minted in a tight batch import stay
		// strictly monotonic.
		if lastUUIDSeq == 0x0fff {
			lastUUIDMs++
			lastUUIDSeq = 0
		} else {
			lastUUIDSeq++
		}
		ms = lastUUIDMs
	}
	seq := lastUUIDSeq
	uuidMu.Unlock()

	// 48-bit big-endian Unix timestamp in milliseconds.
	u[0] = byte(ms >> 40)
	u[1] = byte(ms >> 32)
	u[2] = byte(ms >> 24)
	u[3] = byte(ms >> 16)
	u[4] = byte(ms >> 8)
	u[5] = byte(ms)

	// Version 7 (0b0111) + 12-bit monotonic sequence.
	u[6] = 0x70 | byte((seq>>8)&0x0f)
	u[7] = byte(seq & 0xff)

	// Variant RFC 4122/9562 (0b10xx xxxx).
	u[8] = (u[8] & 0x3f) | 0x80
	return u, nil
}

// ParseUUID parses a canonical 36-character hyphenated UUID string (case-insensitive).
func ParseUUID(s string) (UUID, error) {
	s = strings.TrimSpace(s)
	if len(s) != 36 || s[8] != '-' || s[13] != '-' || s[18] != '-' || s[23] != '-' {
		return UUID{}, fmt.Errorf("invalid UUID %q: expected 8-4-4-4-12 hex format", s)
	}
	compact := s[0:8] + s[9:13] + s[14:18] + s[19:23] + s[24:36]
	raw, err := hex.DecodeString(compact)
	if err != nil || len(raw) != 16 {
		return UUID{}, fmt.Errorf("invalid UUID %q: bad hex", s)
	}
	var u UUID
	copy(u[:], raw)
	return u, nil
}

// String renders the canonical lowercase 36-char RFC 9562 UUID string.
func (u UUID) String() string {
	var buf [36]byte
	hex.Encode(buf[0:8], u[0:4])
	buf[8] = '-'
	hex.Encode(buf[9:13], u[4:6])
	buf[13] = '-'
	hex.Encode(buf[14:18], u[6:8])
	buf[18] = '-'
	hex.Encode(buf[19:23], u[8:10])
	buf[23] = '-'
	hex.Encode(buf[24:36], u[10:16])
	return string(buf[:])
}

// IsZero reports whether all 16 bytes are zero.
func (u UUID) IsZero() bool {
	return u == (UUID{})
}

// Version returns the 4-bit UUID version nibble (7 for UUIDv7).
func (u UUID) Version() byte {
	return u[6] >> 4
}

const crockfordAlphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"

// CrockfordBase32 encodes the 128-bit UUID into a 26-char lexicographically
// sortable Crockford Base32 string (ULID-compatible encoding).
func (u UUID) CrockfordBase32() string {
	var out [26]byte
	// 128 bits = 2 bits + 25*5 bits = 26 chars.
	out[0] = crockfordAlphabet[u[0]>>6]
	bitPos := 2
	for i := 1; i < 26; i++ {
		byteIdx := bitPos / 8
		bitOff := bitPos % 8
		var val uint16
		val = uint16(u[byteIdx]) << 8
		if byteIdx+1 < 16 {
			val |= uint16(u[byteIdx+1])
		}
		// Extract 5 bits starting at bitOff from the 16-bit big-endian window.
		shift := 16 - 5 - bitOff
		out[i] = crockfordAlphabet[(val>>shift)&0x1f]
		bitPos += 5
	}
	return string(out[:])
}

// ParseUUIDBytes decodes a 16-byte raw slice into a UUID.
func ParseUUIDBytes(b []byte) (UUID, error) {
	if len(b) != 16 {
		return UUID{}, errors.New("UUID binary representation must be 16 bytes")
	}
	var u UUID
	copy(u[:], b)
	return u, nil
}
