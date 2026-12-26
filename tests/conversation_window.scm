(use-modules (conversation) (stage) (stage-ui) (srfi srfi-1) (srfi srfi-64))
(load "../scheme/conversation-host.scm")

(test-begin "conversation-window")
(define runner (test-runner-current))

(test-assert "conversation frame is always sensitive"
  (eq? #t (assoc-ref (conversation-window-data #f) 'sensitive)))

(let ((argv ((@@ (stage-ui) conversation-window-argv) "agent:thread" "broker" "session:one")))
  (test-equal "builds structured command arguments without a shell"
    '("conversation-window" "agent:thread" "broker" "session:one") argv))
(test-assert "rejects control characters in identity arguments"
  (not ((@@ (stage-ui) conversation-window-argv) "bad\nagent" "broker" #f)))

(test-end "conversation-window")
(exit (if (zero? (test-runner-fail-count runner)) 0 1))
