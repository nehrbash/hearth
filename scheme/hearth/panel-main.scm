;;; guile -L scheme scheme/hearth/panel-main.scm SOCKET NAME [--bin DIR] [--config DIR]
;;;       [--anchor OUTPUT EDGE X Y W H]
;;; Entry point `hearth panel` starts for a config root's panels.
(use-modules (hearth panel-host) (ice-9 match))

(define (options args)
  (let loop ((args args) (bin #f) (config #f) (anchor #f))
    (match args
      (() (list bin config anchor))
      (("--bin" dir . rest) (loop rest dir config anchor))
      (("--config" dir . rest) (loop rest bin dir anchor))
      (("--anchor" o e x y w h . rest) (loop rest bin config (list o e x y w h)))
      (_ (error "Unknown panel-main argument" args)))))

(match (cdr (command-line))
  ((socket name . rest)
   (match (options rest)
     ((bin config anchor)
      ;; Workers resolve their programs through this when a panel names them by role.
      (when bin (setenv "HEARTH_BIN" bin))
      (run-panel name #:socket socket #:config-dir config #:anchor anchor #:channel "desktop")
      (exit 0))))
  (_ (format (current-error-port) "Usage: panel-main.scm SOCKET NAME [--bin DIR] [--config DIR] [--anchor O E X Y W H]\n")
     (exit 2)))
