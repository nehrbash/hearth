(define-module (stage-control)
  #:use-module (ui)
  #:use-module (json)
  #:use-module (ice-9 rdelim)
  #:export (stage-overlay-command!))

;; Sends one control command to a stage overlay. Returns #f when the overlay
;; did not accept it, so callers retry instead of assuming it took effect.
(define (stage-overlay-command! control-path command)
  (catch #t
    (lambda ()
      (let ((port (socket AF_UNIX SOCK_STREAM 0)))
        (dynamic-wind
          (lambda () #t)
          (lambda ()
            (connect port AF_UNIX control-path)
            (ui-write-json! port `((command . ,command)))
            (let ((reply (read-line port)))
              (and (string? reply) (eq? #t (ui-field (json-string->scm reply) "ok")))))
          (lambda () (close-port port)))))
    (lambda (key . args)
      (when (memq key '(quit interrupt)) (apply throw key args))
      #f)))
