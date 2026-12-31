(define-module (design-board)
  #:pure
  #:use-module (hearth pure)
  #:use-module (hearth view)
  #:export (board))

(define-component (pill label action fill tone border)
  (row #:press action #:justify "center" #:align "center"
       #:pad 'small #:radius 8 #:fill fill #:border border #:shrink 0
    (text label #:tone tone #:size 'smaller #:weight 600)))

(define-component (note-line note)
  (row #:gap 'small #:align "start" #:shrink 0
    (column #:pad #(6 0 0 0) #:shrink 0
      (dot 'text-muted 4))
    (text note #:tone 'text-muted #:size 'smaller #:overflow "wrap"
          #:grow 1 #:basis 0 #:min-width 0)))

(define-component (card title summary swatches notes
                        selected? approved? select approve)
  (with-state ((open? #f))
    (column #:fill (if selected? 'surface-raised 'surface)
            #:border (if selected? 'primary 'surface-raised)
            #:radius 12 #:pad 'medium #:gap 'medium #:align "stretch"
      ;; Only this block selects, so that no pressable sits inside another.
      (column #:press select #:gap 'small #:align "stretch" #:shrink 0
        (row #:gap 'small #:align "center"
          (text (if selected? "SELECTED" "PROPOSAL")
                #:tone (if selected? 'primary 'text-muted)
                #:size 'small #:weight 700 #:grow 1)
          (and approved?
               (row #:gap 'extra-small #:align "center"
                 (dot 'primary 6)
                 (text "Approved" #:tone 'primary #:size 'small #:weight 600))))
        (text title #:tone 'text #:size 'larger #:weight 700)
        (text summary #:tone 'text-muted #:size 'normal #:overflow "wrap")
        (row #:gap 'small #:wrap #t #:pad #(4 0 0 0)
          (map (lambda (tone) (dot tone 14)) swatches)))
      (divider)
      (and (pair? notes)
           (pill (format #f "~a notes (~a)"
                         (if open? "Hide" "Show")
                         (length notes))
                 (lambda () (set! open? (not open?)))
                 (if selected? 'surface-raised 'surface)
                 'text-muted
                 (if selected? 'surface-raised 'surface)))
      (if (and open? (pair? notes))
          (scroll #:grow 1 #:basis 0 #:min-height 0
                  #:gap 'small #:align "stretch"
            (map (lambda (note) (note-line note)) notes))
          (spacer))
      (pill (if approved? "Withdraw approval" "Approve")
            approve
            (if approved? 'surface 'primary)
            (if approved? 'text 'on-primary)
            (if approved? 'text-muted 'primary)))))

(define-component (board proposals)
  (with-state ((selected #f)
               (approved '()))
    (let ((approved-count
           (count (lambda (proposal) (member (car proposal) approved))
                  proposals))
          (chosen
           (find (lambda (proposal) (equal? (car proposal) selected))
                 proposals)))
      (column #:width 760 #:height 520 #:fill 'background
              #:pad 'large #:gap 'medium #:align "stretch"
        (row #:gap 'medium #:align "center" #:shrink 0
          (text "Design review" #:tone 'text #:size 'large #:weight 700
                #:grow 1)
          (text (format #f "~a of ~a approved"
                        approved-count (length proposals))
                #:tone 'text-muted #:size 'smaller))
        (divider)
        (row #:gap 'medium #:align "stretch" #:grow 1 #:basis 0 #:min-height 0
          (each (proposal proposals #:key (car proposal))
            (match proposal
              ((id title summary swatches notes)
               (card title summary swatches notes
                     (equal? id selected)
                     (and (member id approved) #t)
                     (lambda ()
                       (set! selected (if (equal? id selected) #f id)))
                     (lambda ()
                       (set! approved
                             (if (member id approved)
                                 (delete id approved)
                                 (cons id approved))))
                     #:grow 1 #:shrink 1 #:basis 0 #:min-width 0)))))
        (divider)
        (text (if chosen
                  (format #f "Selected: ~a" (cadr chosen))
                  "No proposal selected")
              #:tone 'text-muted #:size 'smaller #:shrink 0)))))
