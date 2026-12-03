(define-module (controls)
  #:use-module (theme)
  #:export (control-button! control-gap control-padding control-font))

(define (control-gap name)
  (or (assq-ref spacing name) (assq-ref spacing 'medium)))

(define (control-padding name)
  (or (assq-ref padding name) (assq-ref padding 'medium)))

(define (control-font name)
  (or (assq-ref font-size name) (assq-ref font-size 'normal)))

(define* (control-button! draw! x y width height label shade action
                          #:optional (text-size (control-font 'normal)))
  (draw! 'button x y width height label shade action text-size))
