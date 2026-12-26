;; External helpers (text layout, renderer inspect) run under a deadline, and every way
;; one can fail surfaces as an error instead of a hang or an empty result.
(use-modules (ui) (stage-ui) (srfi srfi-1))
(define (check value message) (unless value (error message)))

(sigaction SIGPIPE SIG_IGN)
(define directory (mkdtemp (string-copy "/tmp/stage-helper-XXXXXX")))
(define shell (or (search-path (parse-path (getenv "PATH")) "sh") (error "No shell found for helper fixtures")))
(define (helper body)
  (let ((path (string-append directory "/helper")))
    (when (file-exists? path) (delete-file path))
    (call-with-output-file path (lambda (port) (format port "#!~a\n~a\n" shell body)))
    (chmod path #o755)
    path))
(define (seconds thunk)
  (let ((start (get-internal-real-time)))
    (thunk)
    (/ (- (get-internal-real-time) start) 1.0 internal-time-units-per-second)))

(define small '(("x" 10 14)))
;; More than a pipe buffer, so a helper that never reads blocks the write.
(define large (map (lambda (_) (list (make-string 4000 #\x) 100 14)) (iota 20)))
(define (layout-error bin items)
  (catch #t
    (lambda () ((stage-hearth-text-layout bin #:seconds 0.2) items) #f)
    (lambda (key . args) (format #f "~a" args))))

(let ((bin (helper "cat >/dev/null; echo '{\"ok\":true,\"items\":[{\"ok\":true,\"lines\":[\"x\"],\"widths\":[1],\"line_height\":18.9,\"height\":18.9}]}'")))
  (check (equal? '(("x")) (map (lambda (r) (vector->list (ui-field r "lines"))) ((stage-hearth-text-layout bin) small)))
         "helper reply parsed"))

(for-each
  (lambda (name body items)
    (let* ((err #f) (took (seconds (lambda () (set! err (layout-error (helper body) items))))))
      (check (and err (string-contains err "timed out")) (string-append name " times out"))
      (check (< took 5) (string-append name " is bounded by the deadline"))))
  '("a helper hanging after its first byte" "a helper that never reads" "a helper that replies but never exits")
  '("cat >/dev/null; printf '{'; exec sleep 30"
    "exec sleep 30"
    "cat >/dev/null; echo '{\"ok\":true,\"items\":[]}'; exec 1>&-; exec sleep 30")
  (list small large small))

(let ((err (layout-error (helper "cat >/dev/null; exec yes") small)))
  (check (and err (or (string-contains err "too large") (string-contains err "timed out"))) "unbounded output is refused"))
(let ((err (layout-error (helper "exit 3") large)))
  (check (and err (not (string-contains err "timed out"))) "helper that exits without reading fails promptly"))
(let ((err (layout-error (helper "cat >/dev/null; exit 0") small)))
  (check (and err (string-contains err "without a reply")) "helper exiting without a reply is explicit"))
(let ((err (layout-error (helper "cat >/dev/null; echo '{\"ok\":false,\"error\":\"bad-request\",\"message\":\"items[0].text too long\"}'; exit 1") small)))
  (check (and err (string-contains err "items[0].text too long")) "bad-request message surfaces"))
(check (layout-error (string-append directory "/missing") small) "missing helper binary is an error")

(let ((m (resolve-module '(stage-ui)))
      (shot (lambda ()
              (parameterize (((@@ (stage-ui) inspect-seconds) 0.2))
                ((@@ (stage-ui) screenshot-of) '())))))
  (module-set! m 'inspect-bin (helper "echo '{\"ok\":false,\"error\":\"no overlay\"}'; exit 1"))
  (check (equal? #f (ui-field (shot) "available")) "a refused inspect yields no screenshot")
  (module-set! m 'inspect-bin (helper "exec sleep 30"))
  (check (< (seconds (lambda () (check (string-contains (ui-field (shot) "reason") "inspect failed") "a hung inspect is reported"))) 5)
         "a hung inspect is cut off at its deadline"))

(delete-file (string-append directory "/helper"))
(rmdir directory)
(display "stage helper tests passed\n")
