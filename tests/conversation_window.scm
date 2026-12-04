(use-modules (conversation) (stage) (stage-ui) (srfi srfi-1) (srfi srfi-64))
(load "../scheme/conversation-host.scm")

(test-begin "conversation-window")
(define runner (test-runner-current))

(let* ((conversation (make-conversation))
       (command (conversation-action! conversation '(open "participant" "origin" "session:one"))))
  (test-equal "opens the requested participant" "participant"
    (assoc-ref (cdr command) 'participant))
  (test-equal "keeps the broker origin" "origin"
    (assoc-ref (cdr command) 'origin))
  (test-equal "attaches to the exact session" "session:one"
    (assoc-ref (cdr command) 'session))
  (test-equal "retains exact identity for reconnect" "session:one"
    (assoc-ref (conversation-snapshot conversation) 'session)))

(test-assert "conversation frame is always sensitive"
  (eq? #t (assoc-ref (conversation-window-data #f) 'sensitive)))

(let ((argv ((@@ (stage-ui) conversation-window-argv) "agent:thread" "broker" "session:one")))
  (test-equal "builds structured command arguments without a shell"
    '("conversation-window" "agent:thread" "broker" "session:one") argv))
(test-assert "rejects control characters in identity arguments"
  (not ((@@ (stage-ui) conversation-window-argv) "bad\nagent" "broker" #f)))

(let* ((st (make-stage))
       (conversation (stage-conversation st)))
  (conversation-action! conversation '(open "participant" "origin"))
  (call-with-values
    (lambda () (conversation-window-scene st))
    (lambda (nodes actions)
      (test-assert "renders a native conversation scene" (and (vector? nodes) (> (vector-length nodes) 0)))
      (test-assert "includes a close action" (any (lambda (entry) (equal? (cdr entry) '(conversation close))) actions)))))

(let* ((st (make-stage))
       (conversation (stage-conversation st)))
  (conversation-action! conversation '(open "participant" "origin"))
  (conversation-viewport! conversation 100 10)
  (do ((i 0 (+ i 1))) ((= i 50))
    (stage-scroll-input! st '(conversation scroll) '((delta_y . -4))))
  (test-equal "small touchpad scroll deltas accumulate" 79
    (conversation-scroll-line conversation)))

(test-end "conversation-window")
(exit (if (zero? (test-runner-fail-count runner)) 0 1))
