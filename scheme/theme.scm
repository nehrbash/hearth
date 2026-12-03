(define-module (theme)
  #:export (woodland-colors spacing padding font-size theme-color theme-linear-color))

(define woodland-colors
  '((background . #(0.050 0.070 0.055 1))
    (surface . #(0.095 0.130 0.105 1))
    (surface-raised . #(0.150 0.190 0.150 1))
    (bark . #(0.210 0.160 0.115 1))
    (primary . #(0.36 0.58 0.32 1))
    (primary-soft . #(0.20 0.34 0.20 1))
    (accent . #(0.90 0.68 0.28 1))
    (text . #(0.92 0.94 0.86 1))
    (text-muted . #(0.76 0.82 0.72 1))
    (danger . #(0.80 0.29 0.24 1))
    (scrim . #(0 0 0 0.72))))

(define (theme-linear-color color)
  (vector (expt (vector-ref color 0) 2.2)
          (expt (vector-ref color 1) 2.2)
          (expt (vector-ref color 2) 2.2)
          (vector-ref color 3)))

(define (theme-color name)
  (theme-linear-color (assq-ref woodland-colors name)))

(define spacing
  '((extra-small . 4) (small . 8) (medium . 12) (large . 16)
    (large-increased . 20) (extra-large . 28) (extra-large-increased . 32)
    (extra-extra-large . 48)))

(define padding spacing)

(define font-size
  '((small . 11) (smaller . 12) (normal . 13) (larger . 15)
    (large . 18) (extra-large . 28)))
