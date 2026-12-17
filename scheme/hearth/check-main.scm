;;; guile -L scheme scheme/hearth/check-main.scm DIR
;;; Loads DIR the way a panel controller does and fails when panels.json names
;;; a panel that config.scm never registers, or gives one an unusable align.
(use-modules (hearth panel) (hearth panel-host) (hearth config) (hearth theme) (ice-9 match))

(match (cdr (command-line))
  ((dir)
   (panel-manifest-load! dir)
   (let ((tokens (string-append dir "/tokens.json")))
     (when (file-exists? tokens) (theme-load-json! tokens)))
   (config-load! dir)
   (for-each (lambda (name) (manifest-placement dir name)) (registered-panels))
   (let ((missing (panel-manifest-unregistered)))
     (unless (null? missing)
       (format (current-error-port) "panels.json names panels that config.scm does not define-panel: ~{~a~^, ~}\n" missing)
       (exit 1))))
  (_ (format (current-error-port) "Usage: check-main.scm DIR\n") (exit 2)))
