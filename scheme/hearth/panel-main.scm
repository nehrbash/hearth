;;; guile -L scheme scheme/hearth/panel-main.scm SOCKET NAME [--bin DIR] [--config DIR]
;;;       [--anchor OUTPUT EDGE X Y W H [--hover]]
;;; Entry point `hearth panel` starts for a config root's panels.
(use-modules (hearth panel-host) (ice-9 match))

(define (options args)
  (let loop ((args args) (bin #f) (config #f) (anchor #f) (hover? #f))
    (match args
      (() (list bin config anchor hover?))
      (("--bin" dir . rest) (loop rest dir config anchor hover?))
      (("--config" dir . rest) (loop rest bin dir anchor hover?))
      (("--anchor" o e x y w h . rest) (loop rest bin config (list o e x y w h) hover?))
      (("--hover" . rest) (loop rest bin config anchor #t))
      (_ (error "Unknown panel-main argument" args)))))

(match (cdr (command-line))
  ((socket name . rest)
   (match (options rest)
     ((bin config anchor hover?)
      (run-panel name #:socket socket #:config-dir config #:bin-dir bin #:anchor anchor
                 #:hover? hover? #:channel "desktop")
      (exit 0))))
  (_ (format (current-error-port) "Usage: panel-main.scm SOCKET NAME [--bin DIR] [--config DIR] [--anchor O E X Y W H [--hover]]\n")
     (exit 2)))
