# In the VM, as root: freeze.pl WINDOW OLD_MES NEW_MES. Wait for the exact moment of the Mes upgrade, freeze bold-helperd there, print the state.
use strict; use Time::HiRes qw(time usleep); $|=1;
my $w=shift; my $old=shift; my $new=shift; my $st="/Library/Application Support/BoldOS/receipts";
chomp(my $h=`pgrep -x bold-helperd | head -1`); die "no helperd\n" unless $h;
sub has { my $f=shift; open(my $x,"<",$f) or return 0; local $/; my $t=<$x>; close $x; return index($t,$new)>=0 && $t!~/"version"\s*:\s*"\Q$old\E"[^}]*"dir"/ }
sub app_new { open(my $x,"<","$st/app-mes.json") or return 0; local $/; my $t=<$x>; close $x; return $t=~/"dir"\s*:\s*"[^"]*\Q$new\E/ }
sub cnt { my $v=shift; my $n=()=`ps -Axo command`=~/components\/mes\/\Q$v\E\//g; return $n }
my $n0=cnt($old); my $end=time+900; my $hit=0; print "armed $w helperd=$h old_procs=$n0\n";
while(time<$end){
  if($w eq "staged"){ $hit=1 if -d "/Library/BoldOS/components/mes/$new" }
  # A helper program of Mes comes and goes: count from the fewest that were there before the new version came.
  elsif($w eq "stopping"){ my $c=cnt($old); if(-d "/Library/BoldOS/components/mes/$new"){ $hit=1 if $c<$n0 } elsif($c<$n0){ $n0=$c } }
  elsif($w eq "receipt"){ $hit=1 if has("$st/component-mes.json") }
  elsif($w eq "last"){ $hit=1 if app_new() }
  elsif($w eq "starting"){ $hit=1 if cnt($new)>0 }
  if($hit){ kill 'STOP',$h; last } usleep($w=~/receipt|last/?100:3000);
}
print $hit?"FROZEN":"MISSED"," $w comp_receipt_new=",has("$st/component-mes.json")||0," app_receipt_new=",app_new()||0," old_procs=",cnt($old)," new_procs=",cnt($new),"\n";
