(define-module (hearth controls)
  #:use-module (hearth theme)
  #:use-module (srfi srfi-1)
  #:export (control-button! control-gap control-padding control-font
            scene-button-nodes control-key-activate?
            layout-row layout-column layout-scroll layout-text layout-fill layout-button
            layout-document layout-image with-scroll))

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
  (or (assq-ref (theme-spacings) name) (theme-spacing 'medium)))

(define (control-padding name) (control-gap name))

(define (control-font name)
  (or (assq-ref (theme-font-sizes) name) (theme-font-size 'normal)))

(define* (control-button! draw! x y width height label shade action
                          #:optional (text-size (control-font 'normal)))
  (draw! 'button x y width height label shade action text-size))

(define* (scene-button-nodes key x y width height label enabled? style
                             #:key (text-size (control-font 'normal))
                             (text-suffix "-text") (text-top 5)
                             (text-left 8) (text-width (- width text-left 8))
                             (text-height (- height 10)) (radius (/ height 2)))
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
        (bounds . ,(vector 0 0 width height)) (radius . ,radius) (color . ,button-color)
        (states . ((focus . ((color . ,(theme-color 'accent)))))))
      `((key . ,(string-append key text-suffix)) (parent . ,key)
        (kind . "text") (order . 1)
        (bounds . ,(vector text-left text-top text-width text-height))
        (text . ,label) (font_size . ,text-size) (color . ,label-color) (overflow . "ellipsis")
        (states . ((focus . ((color . ,(theme-color 'background))))))))))

;; Layout combinators return node lists whose first node is the subtree root; a
;; container adopts every child root, so subtrees nest without naming parents.
(define (adopt key children)
  (append-map (lambda (nodes)
                (map (lambda (node) (if (assq 'parent node) node (acons 'parent key node)))
                     nodes))
              (filter pair? children)))

(define (flow-root? node)
  (and (not (assq 'parent node))
       (let ((layout (assq-ref node 'layout)))
         (and layout (not (equal? (assq-ref layout 'position) "absolute"))))))

;; `children` lists the flow child roots (laid out, not absolute) in order; the renderer rejects a
;; list that disagrees with the group's actual flow children, so a changed child set resends it.
;; Every parentless node is adopted, not just each list's head, so every one is listed.
(define (layout-container key direction style children)
  (let ((roots (filter flow-root? (append-map identity (filter pair? children)))))
    (cons `((key . ,key) (kind . "group") (layout . ((direction . ,direction) ,@style))
            (children . ,(list->vector (map (lambda (node) (assq-ref node 'key)) roots))))
          (adopt key children))))

(define (layout-row key style . children) (layout-container key "row" style children))
(define (layout-column key style . children) (layout-container key "column" style children))

;; A column that keeps its children's intrinsic height and scrolls them inside its own
;; bounds; give it a height, a max-height or grow. Rust owns the offset.
(define (layout-scroll key style . children)
  (layout-container key "column" (cons '(overflow . "scroll") style) children))

(define* (layout-text key text #:key (size (control-font 'normal)) (color (theme-color 'text))
                      (overflow "ellipsis") (style '()) (order 1))
  (list `((key . ,key) (kind . "text") (order . ,order) (text . ,text) (font_size . ,size)
          (color . ,color) (overflow . ,overflow) (layout . ,style))))

(define card-radius 14)

;; MARKUP in FORMAT ("markdown", "org" or "notification") as one node that wraps to its
;; width. With LINKS? its links take clicks, and their events carry the target in "link";
;; nothing opens unless the controller does it.
(define* (layout-document key format markup #:key (size (control-font 'normal))
                          (color (theme-color 'text)) (links? #f) (style '()) (order 1))
  (list `((key . ,key) (kind . "document") (order . ,order) (format . ,format) (markup . ,markup)
          (font_size . ,size) (color . ,color)
          (palette . ((muted . ,(theme-color 'text-muted)) (link . ,(theme-color 'primary))
                      (accent . ,(theme-color 'accent)) (code . ,(theme-color 'accent))))
          ,@(if links? '((input . #t)) '())
          (layout . ,style))))

;; More than half of any button's height; the renderer clamps it to a pill.
(define pill-radius 999)

;; Fills its container: the background of a laid-out group.
(define* (layout-fill key color #:key (input? #f) (order -1) (states '()) (radius card-radius))
  (list `((key . ,key) (kind . "rect") (order . ,order) (color . ,color)
          ,@(if (zero? radius) '() `((radius . ,radius)))
          ,@(if input? '((input . #t)) '())
          ,@(if (null? states) '() `((states . ,states)))
          (layout . ((position . "absolute") (left . 0) (top . 0) (right . 0) (bottom . 0))))))

;; Same keys and states as scene-button-nodes, sized by its label instead of coordinates.
(define* (layout-button key label enabled? style
                        #:key (text-size (control-font 'normal)) (layout '()))
  (let ((label-color (theme-color (case style
                                    ((primary) 'on-primary)
                                    ((danger) 'on-danger)
                                    (else (if enabled? 'text 'text-muted))))))
    (append
      (list `((key . ,key) (kind . "group") (order . 3)
              (input . ,enabled?) (input_role . "button") (transitions . ((offset . 80)))
              (states . ((hover . ((offset . #(0 -1)))) (pressed . ((offset . #(0 1))))))
              (layout . ((direction . "row") (align . "center") (justify . "center")
                         (padding . #(8 16 8 16)) (shrink . 0) ,@layout))))
      (adopt key
        (list (layout-fill (string-append key "-bg") (theme-color style)
                           #:states `((focus . ((color . ,(theme-color 'accent)))))
                           #:radius pill-radius)
              (list `((key . ,(string-append key "-text")) (kind . "text") (order . 1)
                      (text . ,label) (font_size . ,text-size) (color . ,label-color)
                      (overflow . "ellipsis") (layout . ())
                      (states . ((focus . ((color . ,(theme-color 'background)))))))))))))

;; Sized by its pixel size and aspect ratio unless `style` gives a width or height; no
;; `bounds` needed. `image` is the {width,height,rgba|png} object.
(define* (layout-image key image #:key (style '()) (order 2) (opacity 1.0))
  (list `((key . ,key) (kind . "image") (order . ,order) (image . ,image)
          (color . ,(vector 1.0 1.0 1.0 opacity)) (layout . ,style))))

;; Asks Rust to move the scroll container that roots `nodes`. `to` is "top", "bottom",
;; "page_up", "page_down" or "offset" with `pixels`; change `id` to repeat a target.
(define* (with-scroll nodes to id #:key pixels)
  (cons (acons 'scroll `((to . ,to) (id . ,id) ,@(if pixels `((pixels . ,pixels)) '()))
               (car nodes))
        (cdr nodes)))
