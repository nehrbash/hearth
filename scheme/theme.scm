(define-module (theme)
  #:use-module ((hearth theme) #:select (theme-install! theme-installed? theme-color theme-linear-color))
  #:re-export (theme-color theme-linear-color)
  #:export (woodland-colors spacing padding font-size))

;; Compatibility shim: callers that predate (hearth theme) get the woodland
;; palette unless something has already installed a theme.

(define (rgb value)
  (vector (/ (logand (ash value -16) #xff) 255.0)
          (/ (logand (ash value -8) #xff) 255.0)
          (/ (logand value #xff) 255.0) 1))

(define woodland-colors
  `((background . ,(rgb #x0c0e13))
    (surface . ,(rgb #x1b1e26))
    (surface-raised . ,(rgb #x252933))
    (bark . ,(rgb #x4a3425))
    (primary . ,(rgb #xc7ae7b))
    (primary-soft . ,(rgb #x514329))
    (on-primary . ,(rgb #x251e10))
    (accent . ,(rgb #xbaa4d0))
    (text . ,(rgb #xefe3ca))
    (text-muted . ,(rgb #xc8c3b9))
    (danger . ,(rgb #xffb4ab))
    (on-danger . ,(rgb #x690005))
    (scrim . #(0 0 0 0.72))))

(define spacing
  '((extra-small . 4) (small . 8) (medium . 12) (large . 16)
    (large-increased . 20) (extra-large . 28) (extra-large-increased . 32)
    (extra-extra-large . 48)))

(define padding spacing)

(define font-size
  '((small . 11) (smaller . 12) (normal . 13) (larger . 15)
    (large . 18) (extra-large . 28)))

(unless (theme-installed?)
  (theme-install! #:colors woodland-colors #:spacing spacing #:font-size font-size))
