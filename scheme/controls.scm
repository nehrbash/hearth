(define-module (controls)
  #:use-module (theme)
  #:export (control-button! control-gap control-padding control-font
            scene-button-nodes control-key-activate?))

(define (control-key-activate? message)
  (define (field name)
    (or (assoc-ref message name) (assq-ref message (string->symbol name))))
  (let ((modifiers (field "modifiers")))
    (and (equal? (field "event") "keypress")
         (member (field "name") '("Return" "space"))
         (not (eq? (field "repeat") #t))
         (or (not modifiers) (null? modifiers)
             (and (vector? modifiers) (zero? (vector-length modifiers)))))))

(define (control-gap name)
  (or (assq-ref spacing name) (assq-ref spacing 'medium)))

(define (control-padding name)
  (or (assq-ref padding name) (assq-ref padding 'medium)))

(define (control-font name)
  (or (assq-ref font-size name) (assq-ref font-size 'normal)))

(define* (control-button! draw! x y width height label shade action
                          #:optional (text-size (control-font 'normal)))
  (draw! 'button x y width height label shade action text-size))

(define* (scene-button-nodes key x y width height label enabled? style
                             #:key (text-size (control-font 'normal))
                             (text-suffix "-text") (text-top 5)
                             (text-left 8) (text-width (- width text-left 8))
                             (text-height (- height 10)))
  (let ((button-color (theme-color style))
        (label-color (theme-color (case style
                                    ((primary) 'on-primary)
                                    ((danger) 'on-danger)
                                    (else (if enabled? 'text 'text-muted))))))
    (list
      `((key . ,key) (kind . "group") (order . 3)
        (bounds . ,(vector 0 0 width height)) (offset . ,(vector x y))
        (input . ,enabled?) (input_role . "button") (transitions . ((offset . 80)))
        (states . ((hover . ((offset . ,(vector x (- y 1)))))
                   (pressed . ((offset . ,(vector x (+ y 1))))))))
      `((key . ,(string-append key "-bg")) (parent . ,key) (kind . "rect")
        (bounds . ,(vector 0 0 width height)) (color . ,button-color)
        (states . ((focus . ((color . ,(theme-color 'accent)))))))
      `((key . ,(string-append key text-suffix)) (parent . ,key)
        (kind . "text") (order . 1)
        (bounds . ,(vector text-left text-top text-width text-height))
        (text . ,label) (font_size . ,text-size) (color . ,label-color) (overflow . "ellipsis")
        (states . ((focus . ((color . ,(theme-color 'background))))))))))
