;;; guile -L scheme scheme/hearth/check-main.scm DIR
;;; Loads DIR the way a panel controller does and fails when panels.json names
;;; a panel that config.scm never registers.
(use-modules (hearth panel) (hearth config) (hearth theme) (ice-9 match))

(match (cdr (command-line))
  ((dir)
   (panel-manifest-load! dir)
   (let ((tokens (string-append dir "/tokens.json")))
     (when (file-exists? tokens) (theme-load-json! tokens)))
   (config-load! dir)
   (let ((missing (panel-manifest-unregistered)))
     (unless (null? missing)
       (format (current-error-port) "panels.json names panels that config.scm does not define-panel: ~{~a~^, ~}\n" missing)
       (exit 1))))
  (_ (format (current-error-port) "Usage: check-main.scm DIR\n") (exit 2)))
