;; (theme) installs woodland for callers that predate (hearth theme), but never
;; over a theme that something else installed first.
(use-modules (hearth theme))
(define (check value message) (unless value (error message)))
(define (close? a b) (< (abs (- a b)) 1e-9))
(theme-install! #:colors '((primary . #(1.0 0.0 0.0 1))))
(define shim (resolve-module '(theme)))
(check (close? 1.0 (vector-ref (theme-color 'primary) 0)) "shim overwrote an installed theme")
(check (list? (module-ref shim 'woodland-colors)) "shim lost woodland-colors")
(check (pair? (module-ref shim 'spacing)) "shim lost spacing")
(check (eq? (module-ref shim 'padding) (module-ref shim 'spacing)) "padding is not spacing")
(theme-reset!)
(check (not (theme-installed?)) "reset left a theme installed")
(display "hearth theme shim ok\n")
