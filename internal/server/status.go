package server

import (
	"sync"
	"time"
)

// Phase is where background startup (tfx index server + repo tracking) stands.
type Phase string

const (
	PhaseStarting Phase = "starting" // index server process is coming up
	PhaseTracking Phase = "tracking" // server is up, repositories are being added
	PhaseReady    Phase = "ready"
	PhaseError    Phase = "error"
)

// Status lets `treefx serve` listen at once while the index server is still
// starting. The UI polls it and shows progress; API calls made
// before the index server is up fail with a clear message and succeed on retry.
type Status struct {
	mu      sync.Mutex
	phase   Phase
	message string
	since   time.Time
}

// NewStatus returns a Status that starts in the given phase.
func NewStatus(p Phase, msg string) *Status {
	return &Status{phase: p, message: msg, since: time.Now()}
}

// Set records a new phase and message.
func (s *Status) Set(p Phase, msg string) {
	if s == nil {
		return
	}
	s.mu.Lock()
	s.phase, s.message = p, msg
	s.since = time.Now()
	s.mu.Unlock()
}

// Note updates only the message (progress within a phase).
func (s *Status) Note(msg string) {
	if s == nil {
		return
	}
	s.mu.Lock()
	s.message = msg
	s.mu.Unlock()
}

// Snapshot is the JSON form served at /api/status.
type Snapshot struct {
	Phase   Phase  `json:"phase"`
	Message string `json:"message"`
	Seconds int    `json:"seconds"` // time spent in this phase
	Ready   bool   `json:"ready"`   // index server answers /v1/health
}

func (s *Status) snapshot() Snapshot {
	if s == nil {
		return Snapshot{Phase: PhaseReady}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return Snapshot{Phase: s.phase, Message: s.message, Seconds: int(time.Since(s.since).Seconds())}
}
