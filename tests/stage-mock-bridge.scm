;; Mock Weft stage bridge: one request line in, exactly one reply line out. Args: HOST-NAME MODE.
(use-modules (ui) (json) (ice-9 match))
(define reader (ui-reader (current-input-port)))
(define out (current-output-port))
(define mode (caddr (command-line)))
(define snapshot-failed? #f)
(define snapshot
  (let ((s (call-with-input-file "fixtures/stage-domain-snapshot.json" json->scm)))
    (if (equal? mode "gen2") (cons '(generation . "g2") (filter (lambda (p) (not (equal? (car p) "generation"))) s)) s)))
(define (reply id result) (ui-write-json! out `((id . ,id) (ok . #t) (result . ,result))))
(define (fail id code message) (ui-write-json! out `((id . ,id) (ok . #f) (error . ((code . ,code) (message . ,message))))))
(let loop ()
  (let ((m (ui-read-json reader 10)))
    (when m
      (let ((id (ui-field m "id")) (method (ui-field m "method")))
        (match method
          ("hello" (reply id '((protocol . "weft-stage/1") (connection . "local") (channel . "owner") (methods . #()))))
          ("snapshot"
           (if (and (equal? mode "fail-initial-snapshot") (not snapshot-failed?))
               (begin
                 (set! snapshot-failed? #t)
                 (fail id "internal" "workspace unavailable")
                 (display "initial snapshot unavailable\n" (current-error-port))
                 (force-output (current-error-port)))
               (let ((p (ui-field m "params")))
                 (if (and (list? p) (equal? (ui-field p "revision") (ui-field snapshot "revision"))
                          (equal? (ui-field p "generation") (ui-field snapshot "generation")))
                     (reply id `((unchanged . #t) (generation . ,(ui-field snapshot "generation")) (revision . ,(ui-field snapshot "revision"))))
                     (reply id snapshot)))))
          ("renderer-report"
           (reply id '((value . #t) (revision . 10)))
           (display (scm->json-string m) (current-error-port)) (newline (current-error-port)) (force-output (current-error-port))
           (when (and (equal? mode "fail-initial-snapshot") (not (equal? "g2" (ui-field snapshot "generation"))))
             (set! snapshot (cons '(generation . "g2") (filter (lambda (p) (not (equal? (car p) "generation"))) snapshot)))))
          (_ (fail id "stale-generation" "driver epoch is stale")
             (when (equal? mode "die-after-command") (exit 0)))))
      (loop))))
