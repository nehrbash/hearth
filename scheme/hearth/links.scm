(define-module (hearth links)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:export (safe-url link-opener open-link! reap-links!))

;; Opening the targets that documents report: only web and mail addresses, whatever the
;; document says.

(define (safe-url url)
  (and (string? url)
       (< (string-length url) 2048)
       (any (lambda (scheme) (string-prefix-ci? scheme url)) '("http://" "https://" "mailto:"))
       (not (string-index url (lambda (c) (or (char-whitespace? c) (< (char->integer c) 32)))))
       url))

;; URL -> the opening process's id, or #f.
(define link-opener
  (make-parameter
   (lambda (url)
     (catch #t
       (lambda () (spawn "xdg-open" (list "xdg-open" url) #:search-path? #t))
       (lambda _ #f)))))

(define opened '())

(define (reap-links!)
  (set! opened (filter (lambda (pid)
                         (false-if-exception (zero? (car (waitpid pid WNOHANG)))))
                       opened)))

;; #t when something was started for URL.
(define (open-link! url)
  (reap-links!)
  (let ((pid (and (safe-url url) ((link-opener) url))))
    (when (integer? pid) (set! opened (cons pid opened)))
    (and pid #t)))
